//! The daemon core: owns threads, live agent processes (`claude`, or
//! `copilot` for Copilot threads), the event bus.
//!
//! Locking: `Inner::st` and `Inner::store` are std mutexes and are never held
//! across an `.await`. Transcript refreshes are serialized by an async mutex
//! so incremental diffs reach clients in order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use burrow_adapter::claude::{ClaudeAdapter, ClaudeConfig};
use burrow_adapter::copilot::{CopilotAdapter, CopilotConfig};
use burrow_adapter::{
    AgentAdapter, AgentEvent, ForkError, ForkPoint, Launch, PermissionAnswer, RunOpts,
    SessionControl,
};
use burrow_protocol::{
    self as proto, Anchor, BringBackChip, ClientEnvelope, ClientMsg, DeltaKind, ErrorCode,
    ImportableProject, ImportableSession, Message, MessageKind, PermissionRequest, Role,
    ServerEvent, ServerMsg, Thread, ThreadId, ThreadState, backends, palette, settings,
};
use tokio::sync::{broadcast, mpsc};

use crate::dictation::{self, Dictation};
use crate::store::Store;
use crate::uploads::{self, UploadError};

pub const BRING_BACK_PROMPT: &str = "Summarize what this branch of the conversation found, for the parent \
conversation it was forked from. Be concise: 2-6 sentences or a short bullet list, no preamble, and do not \
use any tools. Focus on conclusions and anything the parent thread should act on.";

/// Characters of context kept on each side of an anchor (text-quote selector).
const CONTEXT_CHARS: usize = 32;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub data_dir: PathBuf,
    pub claude: ClaudeConfig,
    /// The GitHub Copilot backend; `None` turns it off. `burrowd serve`
    /// turns it on; nothing else does, so tests never touch ~/.copilot.
    pub copilot: Option<CopilotConfig>,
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
    /// Speech-to-text API for `Transcribe`; `None` turns dictation off.
    /// `burrowd serve` fills it from config.toml and the environment
    /// (`dictation::from_env`); nothing else reads the environment, so tests
    /// never pick up a developer's API keys.
    pub dictation: Option<dictation::Provider>,
}

impl DaemonConfig {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            claude: ClaudeConfig::default(),
            copilot: None,
            mcp_command: None,
            watch_sessions: true,
            mirror_sessions: true,
            reap_interval: Duration::from_secs(15),
            dictation: None,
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
}

/// What a live process runs with, compared with its thread's settings.
#[derive(Debug, Clone, PartialEq)]
struct LiveOptions {
    model: Option<String>,
    effort: Option<String>,
    ultracode: bool,
}

impl LiveOptions {
    fn of(t: &Thread) -> Self {
        Self {
            model: t.model.clone(),
            effort: t.effort.clone(),
            ultracode: t.ultracode,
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
            sent.push((c.set_model(m), OptionChange::Model));
        }
        if want.effort != self.options.effort {
            let r = c.apply_settings(serde_json::json!({ "effortLevel": want.effort }));
            sent.push((r, OptionChange::Effort));
        }
        if want.ultracode != self.options.ultracode {
            let r = c.apply_settings(serde_json::json!({ "ultracode": want.ultracode }));
            sent.push((r, OptionChange::Ultracode(want.ultracode)));
        }
        self.options = want.clone();
        let mut ids = Vec::new();
        for (r, change) in sent {
            match r {
                Ok(id) => {
                    self.unanswered.insert(id.clone(), change);
                    ids.push(id);
                }
                // The process is gone or going: relaunch with flags.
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
    next_generation: u64,
    /// Messages waiting for the current turn to end.
    queued: HashMap<ThreadId, VecDeque<String>>,
    /// Forks waiting for their parent's turn to end: child → first prompt.
    deferred: HashMap<ThreadId, String>,
    /// Last transcript view sent per thread.
    transcripts: HashMap<ThreadId, Vec<Message>>,
    interrupting: HashSet<ThreadId>,
    refresh_pending: HashSet<ThreadId>,
    /// A mirror sync is scheduled.
    sync_pending: bool,
    /// Claude Code's title for each mirrored session at the last sync, so a
    /// rename there is followed but a rename in Burrow isn't undone.
    synced_titles: HashMap<String, String>,
}

struct Inner {
    cfg: DaemonConfig,
    adapter: Arc<ClaudeAdapter>,
    copilot: Option<Arc<CopilotAdapter>>,
    /// Absolute `<data dir>/uploads`, readable by every session (`--add-dir`).
    uploads: PathBuf,
    /// One client for every dictation, so its connection is reused.
    dictation: Option<Arc<Dictation>>,
    store: Mutex<Store>,
    st: Mutex<State>,
    bus: broadcast::Sender<ServerMsg>,
    seq: AtomicU64,
    refresh_lock: tokio::sync::Mutex<()>,
    sync_lock: tokio::sync::Mutex<()>,
    /// Backend problems clients should see (e.g. `claude` not signed in).
    problems: Mutex<Vec<String>>,
    watchers: Mutex<Vec<notify::RecommendedWatcher>>,
}

#[derive(Clone)]
pub struct Daemon(Arc<Inner>);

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
    ]
    .iter()
    .any(|k| m.contains(k))
}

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
pub fn thread_view(t: &Thread, parsed: &burrow_adapter::ParsedSession) -> Vec<Message> {
    let mut msgs = match &t.anchor {
        None => parsed.messages_after(None).unwrap_or_default(),
        Some(a) => match &a.fork_at_uuid {
            None => vec![],
            Some(at) => parsed
                .messages_after(Some(at))
                .unwrap_or_else(|| parsed.messages_since(t.created_at - 5_000)),
        },
    };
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

impl Daemon {
    /// Opens the store, normalizes threads left running by a previous process,
    /// and starts background tasks. Must run inside a tokio runtime.
    pub async fn start(cfg: DaemonConfig) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        std::fs::create_dir_all(cfg.data_dir.join("mcp"))?;
        // Absolute: sessions run in their own cwd.
        let uploads = cfg.data_dir.join("uploads");
        std::fs::create_dir_all(&uploads)?;
        let uploads = std::fs::canonicalize(&uploads)?;
        let store = Store::open(&cfg.data_dir.join("burrow.db")).context("open burrow.db")?;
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
        let copilot = cfg
            .copilot
            .clone()
            .map(|c| Arc::new(CopilotAdapter::new(c)));
        let dictation = cfg.dictation.clone().map(|p| Arc::new(Dictation::new(p)));
        let d = Daemon(Arc::new(Inner {
            cfg,
            adapter,
            copilot,
            uploads,
            dictation,
            store: Mutex::new(store),
            st: Mutex::new(State {
                threads: threads.into_iter().map(|t| (t.id.clone(), t)).collect(),
                ..Default::default()
            }),
            bus,
            seq: AtomicU64::new(1),
            refresh_lock: tokio::sync::Mutex::new(()),
            sync_lock: tokio::sync::Mutex::new(()),
            problems: Mutex::new(Vec::new()),
            watchers: Mutex::new(Vec::new()),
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
        }
        d.spawn_reaper();
        d.spawn_upload_pruning();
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

    /// The adapter that runs threads of `backend`.
    fn agent(&self, backend: &str) -> anyhow::Result<Arc<dyn AgentAdapter>> {
        match backend {
            backends::CLAUDE => Ok(self.0.adapter.clone()),
            backends::COPILOT => match &self.0.copilot {
                Some(c) => Ok(c.clone()),
                None => anyhow::bail!("the GitHub Copilot backend is off in this burrowd"),
            },
            other => anyhow::bail!("unknown backend {other}"),
        }
    }

    /// The backend new sessions get unless they ask for one.
    fn default_backend(&self) -> String {
        match self.setting(settings::DEFAULT_BACKEND).as_str() {
            backends::COPILOT if self.0.copilot.is_some() => backends::COPILOT.into(),
            _ => backends::CLAUDE.into(),
        }
    }

    /// Checks the default backend's installation (version, sign-in) and
    /// keeps its problems for clients that connect (see [`Self::problems`]).
    pub async fn check_backends(&self) -> burrow_adapter::BackendStatus {
        let st = match self.agent(&self.default_backend()) {
            Ok(a) => a.check().await,
            Err(_) => self.0.adapter.check().await,
        };
        self.set_problems(st.problems.clone());
        st
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ServerMsg> {
        self.0.bus.subscribe()
    }

    pub fn wrap(&self, event: ServerEvent) -> ServerMsg {
        ServerMsg {
            seq: self.0.seq.fetch_add(1, Ordering::Relaxed),
            event,
        }
    }

    fn emit(&self, event: ServerEvent) {
        let _ = self.0.bus.send(self.wrap(event));
    }

    fn setting(&self, key: &str) -> String {
        self.0
            .store
            .lock()
            .unwrap()
            .settings()
            .ok()
            .and_then(|s| s.into_iter().find(|(k, _)| k == key).map(|(_, v)| v))
            .unwrap_or_default()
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
        let st = self.0.st.lock().unwrap();
        let mut threads: Vec<Thread> = st.threads.values().cloned().collect();
        threads.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        let mut active: Vec<&Thread> = threads.iter().filter(|t| t.is_active()).collect();
        active.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        let active = active.into_iter().map(|t| t.id.clone()).collect();
        drop(st);
        ServerEvent::Snapshot {
            protocol: proto::PROTOCOL_VERSION,
            threads,
            active,
            settings: self.0.store.lock().unwrap().settings().unwrap_or_default(),
            features: self.features(),
        }
    }

    /// Optional capabilities clients may offer (`burrow_protocol::features`).
    fn features(&self) -> Vec<String> {
        let mut features = vec![proto::features::UPLOAD.to_string()];
        if self.0.dictation.is_some() {
            features.push(proto::features::DICTATION.to_string());
        }
        if self.0.copilot.is_some() {
            features.push(proto::features::COPILOT.to_string());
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

    /// Mutates a thread, persists it, broadcasts `ThreadUpdated`.
    fn update(&self, id: &str, f: impl FnOnce(&mut Thread)) -> Option<Thread> {
        let t = {
            let mut st = self.0.st.lock().unwrap();
            let t = st.threads.get_mut(id)?;
            f(t);
            t.updated_at = now_ms();
            t.clone()
        };
        if let Err(e) = self.0.store.lock().unwrap().update_thread(&t) {
            tracing::error!(thread = %id, "persist thread: {e:#}");
        }
        self.emit(ServerEvent::ThreadUpdated { thread: t.clone() });
        Some(t)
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

    // ------------------------------------------------------------ requests

    /// Handles one client request. Returns events for the requesting
    /// connection only; broadcasts go through the bus.
    pub async fn handle(&self, env: ClientEnvelope) -> Vec<ServerEvent> {
        let req = env.req;
        let ack = |thread: Option<ThreadId>| ServerEvent::Ack { req, thread };
        let res: ApiResult<Vec<ServerEvent>> = match env.msg {
            ClientMsg::Hello { .. } | ClientMsg::ListTrees => Ok(vec![self.snapshot()]),
            ClientMsg::OpenThread { thread } => self.open_thread(&thread).await.map(|ev| vec![ev]),
            ClientMsg::CloseThread { .. } => Ok(vec![ack(None)]),
            ClientMsg::NewSession {
                cwd,
                text,
                model,
                effort,
                permission_mode,
                ultracode,
                backend,
            } => self
                .new_session(
                    &cwd,
                    &text,
                    NewOptions {
                        backend,
                        model,
                        effort,
                        permission_mode,
                        ultracode,
                    },
                )
                .await
                .map(|id| vec![ack(Some(id))]),
            ClientMsg::SendMessage { thread, text } => self
                .send_message(&thread, &text)
                .await
                .map(|_| vec![ack(None)]),
            ClientMsg::Interrupt { thread } => self.interrupt(&thread).map(|_| vec![ack(None)]),
            ClientMsg::Fork {
                parent,
                message_uuid,
                start,
                end,
                quote,
                text,
                ..
            } => self
                .fork(&parent, &message_uuid, start, end, &quote, &text)
                .await
                .map(|id| vec![ack(Some(id))]),
            ClientMsg::Checkpoint { parent, at, text } => self
                .checkpoint(&parent, at.as_deref(), &text)
                .await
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
                .update(&thread, |t| t.unread = false)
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
                .update(&thread, |t| t.title = Some(title))
                .map(|_| vec![ack(None)])
                .ok_or_else(|| ApiError::not_found("thread")),
            ClientMsg::SetUltracode { thread, on } => {
                self.set_ultracode(&thread, on).map(|_| vec![ack(None)])
            }
            ClientMsg::BringBack { thread } => self.bring_back(&thread).map(|_| vec![ack(None)]),
            ClientMsg::Transcribe { audio, mime } => self
                .transcribe(audio, mime)
                .await
                .map(|text| vec![ServerEvent::Transcription { req, text }]),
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
                .list_importable()
                .await
                .map(|projects| vec![ServerEvent::Importable { projects }]),
            ClientMsg::Import {
                backend,
                session_id,
            } => self
                .import(&backend, &session_id)
                .await
                .map(|id| vec![ack(Some(id))]),
            ClientMsg::GetSettings => Ok(vec![ServerEvent::Settings {
                settings: self.0.store.lock().unwrap().settings().unwrap_or_default(),
            }]),
            ClientMsg::SetSetting { key, value } => {
                let r = self.0.store.lock().unwrap().set_setting(&key, &value);
                match r {
                    Ok(()) => {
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
                        self.emit(ServerEvent::Settings {
                            settings: self.0.store.lock().unwrap().settings().unwrap_or_default(),
                        });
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

    async fn open_thread(&self, id: &str) -> ApiResult<ServerEvent> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let _g = self.0.refresh_lock.lock().await;
        // A thread whose session file doesn't exist yet (just started, or a
        // fork waiting for its parent) has an empty transcript.
        let messages = self.read_view(&t).await.unwrap_or_else(|e| {
            tracing::debug!("open {id}: {e:#}");
            vec![]
        });
        self.0
            .st
            .lock()
            .unwrap()
            .transcripts
            .insert(id.to_string(), messages.clone());
        Ok(ServerEvent::Transcript {
            thread: id.to_string(),
            messages,
        })
    }

    /// A new session's permission mode: the one asked for, else `backend`'s
    /// setting (`inherit`: the agent's own default, no mode).
    fn default_permission_mode(&self, requested: Option<String>, backend: &str) -> Option<String> {
        requested.filter(|m| !m.is_empty()).or_else(|| {
            let d = self.setting(backends::permission_setting(backend));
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
        opts: NewOptions,
    ) -> ApiResult<ThreadId> {
        let NewOptions {
            backend,
            model,
            effort,
            permission_mode,
            ultracode,
        } = opts;
        let backend = match backend.filter(|b| !b.is_empty()) {
            Some(b) if backends::ALL.contains(&b.as_str()) => b,
            Some(b) => {
                return Err(ApiError::new(
                    ErrorCode::BadRequest,
                    format!("unknown backend {b}"),
                ));
            }
            None => self.default_backend(),
        };
        let copilot = backend == backends::COPILOT;
        if copilot && self.0.copilot.is_none() {
            return Err(ApiError::new(
                ErrorCode::Backend,
                "the GitHub Copilot backend is off in this burrowd",
            ));
        }
        let cwd_path = Path::new(cwd);
        if !cwd_path.is_absolute() || !cwd_path.is_dir() {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("{cwd} is not a directory"),
            ));
        }
        if text.trim().is_empty() {
            return Err(ApiError::new(ErrorCode::BadRequest, "empty message"));
        }
        let id = ulid::Ulid::new().to_string();
        let now = now_ms();
        let model = self.option_or_setting(
            model,
            if copilot {
                settings::COPILOT_DEFAULT_MODEL
            } else {
                settings::DEFAULT_MODEL
            },
        );
        let t = Thread {
            id: id.clone(),
            backend: backend.clone(),
            // Copilot assigns the id of a new session itself.
            session_id: if copilot {
                String::new()
            } else {
                uuid::Uuid::new_v4().to_string()
            },
            cwd: cwd.to_string(),
            tree_id: id.clone(),
            parent_id: None,
            title: Some(excerpt(text, 80)),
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
            ultracode: ultracode && !copilot,
        };
        let session_id = Some(t.session_id.clone()).filter(|s| !s.is_empty());
        self.insert_thread(t)?;
        if let Err(e) = self.spawn(&id, Launch::New, session_id).await {
            self.fail(&id, format!("{e:#}"));
            return Err(ApiError::new(ErrorCode::Backend, format!("{e:#}")));
        }
        self.start_turn(&id, text)?;
        Ok(id)
    }

    pub async fn send_message(&self, id: &str, text: &str) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        if text.trim().is_empty() {
            return Err(ApiError::new(ErrorCode::BadRequest, "empty message"));
        }
        let (has_live, held) = {
            let st = self.0.st.lock().unwrap();
            let live = st.live.get(id);
            let held =
                st.deferred.contains_key(id) || live.is_some_and(|l| !l.unanswered.is_empty());
            (live.is_some(), held)
        };
        // Never queue into a running turn (SPEC §5.3: queued mid-turn messages
        // are lost on resume and would blur fork points). Hold it instead,
        // also while a live option change may still be refused.
        if t.state.is_busy() || held {
            self.0
                .st
                .lock()
                .unwrap()
                .queued
                .entry(id.to_string())
                .or_default()
                .push_back(text.to_string());
            return Ok(());
        }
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
        self.start_turn(id, text)
    }

    pub async fn fork(
        &self,
        parent_id: &str,
        message_uuid: &str,
        start: usize,
        end: usize,
        quote: &str,
        question: &str,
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
            backend: parent.backend.clone(),
            session_id: uuid::Uuid::new_v4().to_string(),
            cwd: parent.cwd.clone(),
            tree_id: parent.tree_id.clone(),
            parent_id: Some(parent_id.to_string()),
            title: Some(excerpt(quote, 60)),
            color: None,
            state: ThreadState::Running,
            unread: false,
            model: parent.model.clone(),
            effort: parent.effort.clone(),
            // Forks inherit the parent's permission mode (D10).
            permission_mode: parent.permission_mode.clone(),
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
            }),
            question: Some(question.to_string()),
            last_answer_line: None,
            pending: None,
            error: None,
            ultracode: parent.ultracode,
        };
        let child_session = child.session_id.clone();
        self.insert_thread(child)?;
        let prompt = proto::fork_prompt(quote, question);
        match fork_at {
            Some(at) => {
                self.launch_fork(&id, &parent.session_id, &at, &child_session, &prompt)
                    .await
            }
            None => {
                self.0
                    .st
                    .lock()
                    .unwrap()
                    .deferred
                    .insert(id.clone(), prompt);
            }
        }
        Ok(id)
    }

    /// Checkpoint branch: forks `parent_id` at the end of a turn (the turn
    /// of message `at`, or the latest one) with no highlighted passage; the
    /// parent is left as it is. Any number of checkpoints may share a turn.
    pub async fn checkpoint(
        &self,
        parent_id: &str,
        at: Option<&str>,
        question: &str,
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
            None => view
                .iter()
                .rev()
                .find(|m| m.kind == MessageKind::Text && m.is_anchorable())
                .ok_or_else(|| {
                    ApiError::new(ErrorCode::Unanchorable, "nothing to branch from yet")
                })?,
        };
        let message_uuid = msg.uuid.clone();
        let parent_running = {
            let st = self.0.st.lock().unwrap();
            st.live.get(parent_id).is_some_and(|l| l.turn_running)
                || st.deferred.contains_key(parent_id)
        };
        let point = parsed
            .fork_point(&message_uuid, parent_running)
            .map_err(|e| match e {
                ForkError::NotFound(_) => ApiError::not_found("message"),
                other => ApiError::new(ErrorCode::Unanchorable, other.to_string()),
            })?;
        let fork_at = match &point {
            ForkPoint::At(u) => Some(u.clone()),
            ForkPoint::AfterRunningTurn => None,
        };
        let id = ulid::Ulid::new().to_string();
        let now = now_ms();
        let child = Thread {
            id: id.clone(),
            backend: parent.backend.clone(),
            session_id: uuid::Uuid::new_v4().to_string(),
            cwd: parent.cwd.clone(),
            tree_id: parent.tree_id.clone(),
            parent_id: Some(parent_id.to_string()),
            title: Some(excerpt(question, 60)),
            color: None,
            state: ThreadState::Running,
            unread: false,
            model: parent.model.clone(),
            effort: parent.effort.clone(),
            permission_mode: parent.permission_mode.clone(),
            imported: false,
            created_at: now,
            updated_at: now,
            anchor: Some(Anchor {
                parent_id: parent_id.to_string(),
                message_uuid,
                fork_at_uuid: fork_at.clone(),
                start: 0,
                end: 0,
                quote: String::new(),
                prefix: String::new(),
                suffix: String::new(),
                checkpoint: true,
            }),
            question: Some(question.to_string()),
            last_answer_line: None,
            pending: None,
            error: None,
            ultracode: parent.ultracode,
        };
        let child_session = child.session_id.clone();
        self.insert_thread(child)?;
        match fork_at {
            Some(at) => {
                self.launch_fork(&id, &parent.session_id, &at, &child_session, question)
                    .await
            }
            None => {
                self.0
                    .st
                    .lock()
                    .unwrap()
                    .deferred
                    .insert(id.clone(), question.to_string());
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
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ApiResult<()>> + Send + 'a>> {
        Box::pin(async move { self.send_message(id, text).await })
    }

    /// Boxed (with an explicit `Send`) to break the async recursion
    /// spawn → event pump → deferred fork → spawn.
    fn launch_fork<'a>(
        &'a self,
        child: &'a str,
        parent_session: &'a str,
        at: &'a str,
        child_session: &'a str,
        prompt: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let launch = Launch::Fork {
                parent_session_id: parent_session.to_string(),
                at_uuid: at.to_string(),
            };
            match self
                .spawn(child, launch, Some(child_session.to_string()))
                .await
            {
                Ok(()) => {
                    if let Err(e) = self.start_turn(child, prompt) {
                        self.fail(child, e.message);
                    }
                }
                Err(e) => self.fail(child, format!("{e:#}")),
            }
        })
    }

    /// Starts deferred forks of `parent` now that its turn is over.
    async fn start_deferred_forks(&self, parent_id: &str) {
        let waiting: Vec<(ThreadId, String)> = {
            let st = self.0.st.lock().unwrap();
            st.deferred
                .iter()
                .filter(|(child, _)| {
                    st.threads
                        .get(*child)
                        .and_then(|t| t.anchor.as_ref())
                        .is_some_and(|a| a.parent_id == parent_id)
                })
                .map(|(c, p)| (c.clone(), p.clone()))
                .collect()
        };
        if waiting.is_empty() {
            return;
        }
        let Some(parent) = self.thread(parent_id) else {
            return;
        };
        let parsed = match self.read_parsed(&parent).await {
            Ok(p) => p,
            Err(e) => {
                for (c, _) in waiting {
                    self.0.st.lock().unwrap().deferred.remove(&c);
                    self.fail(&c, format!("could not read the parent transcript: {e:#}"));
                }
                return;
            }
        };
        for (child_id, prompt) in waiting {
            self.0.st.lock().unwrap().deferred.remove(&child_id);
            let Some(child) = self.thread(&child_id) else {
                continue;
            };
            let anchor = child.anchor.clone().unwrap();
            match parsed.fork_point(&anchor.message_uuid, false) {
                Ok(ForkPoint::At(at)) => {
                    if let Err(e) = self.0.store.lock().unwrap().set_fork_at(&child_id, &at) {
                        tracing::error!("persist fork point: {e:#}");
                    }
                    self.update(&child_id, |t| {
                        if let Some(a) = t.anchor.as_mut() {
                            a.fork_at_uuid = Some(at.clone());
                        }
                    });
                    self.launch_fork(
                        &child_id,
                        &parent.session_id,
                        &at,
                        &child.session_id,
                        &prompt,
                    )
                    .await;
                }
                Ok(ForkPoint::AfterRunningTurn) => {
                    unreachable!("asked with last_turn_running = false")
                }
                Err(e) => self.fail(&child_id, e.to_string()),
            }
        }
    }

    pub fn interrupt(&self, id: &str) -> ApiResult<()> {
        if self.thread(id).is_none() {
            return Err(ApiError::not_found("thread"));
        }
        let (was_deferred, control) = {
            let mut st = self.0.st.lock().unwrap();
            st.queued.remove(id);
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
        self.update(id, |t| {
            t.pending = None;
            t.state = ThreadState::Running;
        });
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
        self.update(id, |t| t.color = Some(c.to_string()));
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
        if let Some(cd) = &self.0.cfg.claude.config_dir {
            args.extend(["--claude-config-dir".into(), cd.display().to_string()]);
        }
        if let Some(h) = self.0.cfg.copilot.as_ref().and_then(|c| c.home.as_ref()) {
            args.extend(["--copilot-home".into(), h.display().to_string()]);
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
        // An id the agent picked (a new Copilot session): known now, before
        // anything reads the thread's transcript or mirrors its session.
        if !live.session_id.is_empty() && live.session_id != t.session_id {
            self.update(id, |t| t.session_id = live.session_id.clone());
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
                },
            );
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

    fn start_turn(&self, id: &str, text: &str) -> ApiResult<()> {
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
            .send_user(text)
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
        self.update(id, |t| t.model = model.clone())
            .ok_or_else(|| ApiError::not_found("thread"))?;
        self.sync_options(id);
        Ok(())
    }

    /// Sets the effort for a thread's next turns, like [`Self::set_model`].
    /// Only Claude Code's levels are accepted: a live `claude` takes any
    /// string silently.
    pub fn set_effort(&self, id: &str, effort: Option<String>) -> ApiResult<()> {
        let effort = effort
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty());
        if let Some(e) = &effort
            && !["low", "medium", "high", "xhigh", "max"].contains(&e.as_str())
        {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!("unknown effort {e:?}"),
            ));
        }
        self.update(id, |t| t.effort = effort.clone())
            .ok_or_else(|| ApiError::not_found("thread"))?;
        self.sync_options(id);
        Ok(())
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
        self.update(id, |t| t.ultracode = on)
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
                    self.update(id, |t| t.ultracode = !on);
                    let what = if on { "on" } else { "off" };
                    format!("{agent} could not turn ultracode {what}: {error}")
                }
                OptionChange::Model => restarts("model"),
                OptionChange::Effort => restarts("effort"),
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
                "{agent} did not answer a model, effort or ultracode change in time; \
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

    /// Records backend problems found by the adapter's `check` at startup.
    pub fn set_problems(&self, problems: Vec<String>) {
        *self.0.problems.lock().unwrap() = problems;
    }

    /// Backend problems to show a client that connects. When there were
    /// any, checks again first, so signing in clears them without a restart.
    pub async fn problems(&self) -> Vec<String> {
        if self.0.problems.lock().unwrap().is_empty() {
            return Vec::new();
        }
        self.check_backends().await.problems
    }

    /// A failed turn's message, with what to do about it when we know.
    fn explain_failure(&self, id: &str, message: &str) -> String {
        if !is_auth_failure(message) {
            return message.to_string();
        }
        let copilot = self
            .thread(id)
            .is_some_and(|t| t.backend == backends::COPILOT);
        let hint = if copilot {
            burrow_adapter::copilot::SIGN_IN_PROBLEM
        } else {
            burrow_adapter::claude::SIGN_IN_PROBLEM
        }
        .to_string();
        {
            let mut p = self.0.problems.lock().unwrap();
            if !p.contains(&hint) {
                p.push(hint.clone());
            }
        }
        format!("{message}\n\n{hint}")
    }

    fn fail(&self, id: &str, message: String) {
        let message = self.explain_failure(id, &message);
        tracing::warn!(thread = %id, "{message}");
        self.0.st.lock().unwrap().queued.remove(id);
        self.update(id, |t| {
            t.state = ThreadState::Error;
            t.error = Some(message);
            t.pending = None;
            t.unread = true;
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
            AgentEvent::TextDelta {
                api_id,
                index,
                text,
            } => self.emit(ServerEvent::Delta {
                thread: id.to_string(),
                live_id: proto::live_id(&api_id, index),
                kind: DeltaKind::Text,
                text,
            }),
            AgentEvent::ThinkingDelta {
                api_id,
                index,
                text,
            } => self.emit(ServerEvent::Delta {
                thread: id.to_string(),
                live_id: proto::live_id(&api_id, index),
                kind: DeltaKind::Thinking,
                text,
            }),
            AgentEvent::BlockStop { api_id, index } => {
                self.emit(ServerEvent::MessageComplete {
                    thread: id.to_string(),
                    live_id: proto::live_id(&api_id, index),
                });
                self.schedule_refresh(id);
            }
            AgentEvent::MessageComplete { .. } => self.schedule_refresh(id),
            AgentEvent::ToolUse { name, input, .. } => self.emit(ServerEvent::ToolEvent {
                thread: id.to_string(),
                summary: burrow_adapter::tool_summary::summarize_tool_input(&name, &input),
                name,
                done: false,
            }),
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
                ..
            } => {
                let req = PermissionRequest {
                    id: request_id,
                    summary: burrow_adapter::tool_summary::summarize_tool_input(&tool, &input),
                    is_question: tool == "AskUserQuestion",
                    tool,
                    input,
                };
                self.update(id, |t| {
                    t.state = ThreadState::NeedsInput;
                    t.pending = Some(req.clone());
                });
                self.emit(ServerEvent::PermissionRequest {
                    thread: id.to_string(),
                    request: req,
                });
            }
            AgentEvent::PermissionCancelled { request_id } => {
                if self
                    .thread(id)
                    .and_then(|t| t.pending)
                    .is_some_and(|p| p.id == request_id)
                {
                    self.update(id, |t| {
                        t.pending = None;
                        t.state = ThreadState::Running;
                    });
                }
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
            AgentEvent::Error { message } => tracing::warn!(thread = %id, "agent: {message}"),
            AgentEvent::Exited { code, stderr_tail } => {
                let was_current = {
                    let mut st = self.0.st.lock().unwrap();
                    if st.live.get(id).is_some_and(|l| l.generation == generation) {
                        st.live.remove(id);
                        true
                    } else {
                        false
                    }
                };
                if was_current && self.thread(id).is_some_and(|t| t.state.is_busy()) {
                    let agent = match self.thread(id).map(|t| t.backend) {
                        Some(b) if b == backends::COPILOT => "copilot",
                        _ => "claude",
                    };
                    let mut msg = format!("{agent} exited unexpectedly (code {code:?})");
                    if !stderr_tail.trim().is_empty() {
                        msg.push_str(":\n");
                        msg.push_str(stderr_tail.trim());
                    }
                    let _ = self.refresh(id).await;
                    self.fail(id, msg);
                    self.start_deferred_forks(id).await;
                } else if was_current {
                    // It died while a message waited for its option answers.
                    self.deliver_held(id).await;
                }
            }
            AgentEvent::MessageStart { .. } | AgentEvent::BlockStart { .. } => {}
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
        self.emit(ServerEvent::TurnComplete {
            thread: id.to_string(),
            is_error: failed,
        });
        self.start_deferred_forks(id).await;
        self.deliver_held(id).await;
    }

    /// Sends the next message held while the thread was busy, unless
    /// something still holds it: a turn, or option changes `claude` hasn't
    /// answered (they decide whether the process is restarted first).
    async fn deliver_held(&self, id: &str) {
        let next = {
            let mut st = self.0.st.lock().unwrap();
            if st
                .live
                .get(id)
                .is_some_and(|l| l.turn_running || !l.unanswered.is_empty())
            {
                return;
            }
            st.queued.get_mut(id).and_then(|q| q.pop_front())
        };
        let Some(text) = next else { return };
        let live = self.0.st.lock().unwrap().live.contains_key(id);
        let res = if live {
            self.start_turn(id, &text)
        } else {
            // Stopped for new options: resume with them as flags.
            self.resume_and_send(id, &text).await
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
                        .filter(|(_, l)| {
                            // Not while option answers decide what a held
                            // message runs on.
                            !l.turn_running
                                && l.unanswered.is_empty()
                                && l.last_activity.elapsed() >= timeout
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

    fn view_from(&self, t: &Thread, parsed: &burrow_adapter::ParsedSession) -> Vec<Message> {
        thread_view(t, parsed)
    }

    async fn read_view(&self, t: &Thread) -> anyhow::Result<Vec<Message>> {
        if t.session_id.is_empty() {
            return Ok(vec![]);
        }
        let parsed = self.read_parsed(t).await?;
        Ok(self.view_from(t, &parsed))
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

    /// Re-reads a thread's transcript and broadcasts what changed.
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
        let msgs = self.read_view(&t).await?;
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
        let event = {
            let mut st = self.0.st.lock().unwrap();
            let prev = st.transcripts.get(id);
            let ev = match prev {
                Some(p) if *p == msgs => None,
                Some(p) if p.len() < msgs.len() && msgs[..p.len()] == p[..] => {
                    Some(ServerEvent::MessagesAppended {
                        thread: id.to_string(),
                        messages: msgs[p.len()..].to_vec(),
                    })
                }
                _ => Some(ServerEvent::Transcript {
                    thread: id.to_string(),
                    messages: msgs.clone(),
                }),
            };
            st.transcripts.insert(id.to_string(), msgs);
            ev
        };
        if let Some(ev) = event {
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
        let dir = self.0.adapter.projects_dir();
        if !dir.is_dir() {
            anyhow::bail!("{} does not exist", dir.display());
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if let Ok(ev) = res {
                    for p in ev.paths {
                        if p.extension().is_some_and(|e| e == "jsonl") {
                            let _ = tx.send(p);
                        }
                    }
                }
            })?;
        watcher.watch(&dir, RecursiveMode::Recursive)?;
        self.0.watchers.lock().unwrap().push(watcher);
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            while let Some(path) = rx.recv().await {
                let Some(inner) = weak.upgrade() else { return };
                let d = Daemon(inner);
                let Some(sid) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                    continue;
                };
                // Full transcript refreshes only for threads a client has
                // open or that Burrow runs; mirrored roots get their title
                // and recency from the (debounced) mirror sync.
                let ids: Vec<ThreadId> = {
                    let st = d.0.st.lock().unwrap();
                    st.threads
                        .values()
                        .filter(|t| t.session_id == sid)
                        .filter(|t| !is_mirrored(t) || st.transcripts.contains_key(&t.id))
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
                            .filter(|t| !is_mirrored(t) || st.transcripts.contains_key(&t.id))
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

    /// Mirrors Claude Code's (and, with that backend on, Copilot's) session
    /// lists: every session with at least one prompt becomes a tree, and
    /// mirrored roots follow the agent's title (`/rename`, the desktop
    /// app's titles) and recency. Sessions Burrow started are already
    /// threads and are left alone. Returns how many sessions were imported.
    pub async fn sync_sessions(&self) -> anyhow::Result<usize> {
        if !self.mirroring() {
            return Ok(0);
        }
        let _g = self.0.sync_lock.lock().await;
        let adapter = self.0.adapter.clone();
        let copilot = self.0.copilot.clone();
        let sessions = tokio::task::spawn_blocking(move || {
            let mut all: Vec<(&'static str, _)> = adapter
                .scan_sessions()
                .into_iter()
                .map(|s| (backends::CLAUDE, s))
                .collect();
            if let Some(c) = copilot {
                all.extend(
                    c.scan_sessions()
                        .into_iter()
                        .map(|s| (backends::COPILOT, s)),
                );
            }
            all
        })
        .await?;
        let mut new_threads = Vec::new();
        let mut changed = Vec::new();
        {
            let mut st = self.0.st.lock().unwrap();
            let by_session: HashMap<String, ThreadId> = st
                .threads
                .values()
                .map(|t| (t.session_id.clone(), t.id.clone()))
                .collect();
            for (backend, s) in sessions {
                if s.message_count == 0 || s.cwd.is_empty() {
                    continue;
                }
                let last_title = st
                    .synced_titles
                    .insert(s.session_id.clone(), s.title.clone());
                match by_session.get(&s.session_id) {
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
                        });
                    }
                    Some(id) => {
                        let Some(t) = st.threads.get_mut(id) else {
                            continue;
                        };
                        if !is_mirrored(t) || t.state.is_busy() {
                            continue;
                        }
                        let mut dirty = false;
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
        let imported = new_threads.len();
        for t in new_threads {
            // insert_thread persists and announces it.
            if let Err(e) = self.insert_thread(t) {
                tracing::warn!("mirror import: {}", e.message);
            }
        }
        for t in changed {
            if let Err(e) = self.0.store.lock().unwrap().update_thread(&t) {
                tracing::warn!("mirror update: {e:#}");
            }
            self.emit(ServerEvent::ThreadUpdated { thread: t });
        }
        Ok(imported)
    }

    // ------------------------------------------------------------ import

    pub async fn list_importable(&self) -> ApiResult<Vec<ImportableProject>> {
        let mut sessions: Vec<(&'static str, _)> = self
            .0
            .adapter
            .list_sessions()
            .await?
            .into_iter()
            .map(|s| (backends::CLAUDE, s))
            .collect();
        if let Some(c) = &self.0.copilot {
            sessions.extend(
                c.list_sessions()
                    .await?
                    .into_iter()
                    .map(|s| (backends::COPILOT, s)),
            );
        }
        sessions.sort_by_key(|(_, s)| std::cmp::Reverse(s.updated_at));
        let known: HashMap<String, ThreadId> = {
            let st = self.0.st.lock().unwrap();
            st.threads
                .values()
                .map(|t| (t.session_id.clone(), t.id.clone()))
                .collect()
        };
        let mut projects: Vec<ImportableProject> = Vec::new();
        for (backend, s) in sessions {
            let entry = ImportableSession {
                backend: backend.into(),
                thread_id: known.get(&s.session_id).cloned(),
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

    pub async fn import(&self, backend: &str, session_id: &str) -> ApiResult<ThreadId> {
        let agent = self
            .agent(backend)
            .map_err(|e| ApiError::new(ErrorCode::BadRequest, format!("{e:#}")))?;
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
        })?;
        let _ = self.refresh(&id).await;
        Ok(id)
    }

    // ------------------------------------------------------------ bring back

    pub fn bring_back(&self, child_id: &str) -> ApiResult<()> {
        let child = self
            .thread(child_id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let parent_id = child
            .parent_id
            .clone()
            .ok_or_else(|| ApiError::new(ErrorCode::BadRequest, "a root thread has no parent"))?;
        if child.state.is_busy() {
            return Err(ApiError::new(
                ErrorCode::Busy,
                "wait for this branch to finish",
            ));
        }
        let d = self.clone();
        tokio::spawn(async move {
            let res = d.summarize(&child).await;
            match res {
                Ok(summary) => {
                    let chip = BringBackChip {
                        child_id: child.id.clone(),
                        color: child.color.clone(),
                        quote_excerpt: excerpt(
                            match child.anchor.as_ref() {
                                Some(a) if !a.checkpoint => a.quote.as_str(),
                                _ => child.question.as_deref().unwrap_or(""),
                            },
                            40,
                        ),
                        summary,
                    };
                    d.emit(ServerEvent::BringBackReady {
                        parent: parent_id,
                        chip,
                    });
                }
                Err(e) => d.emit(ServerEvent::Error {
                    req: None,
                    code: ErrorCode::Backend,
                    message: format!("Bring back failed: {e:#}"),
                    thread: Some(child.id.clone()),
                }),
            }
        });
        Ok(())
    }

    /// Asks a throwaway, unpersisted fork of `child` for a summary (SPEC §6.8).
    async fn summarize(&self, child: &Thread) -> anyhow::Result<String> {
        let parsed = self.read_parsed(child).await?;
        let at = parsed
            .last_indexable()
            .context("branch has no messages yet")?
            .uuid
            .clone();
        let opts = RunOpts {
            model: child.model.clone(),
            effort: child.effort.clone(),
            permission_mode: child.permission_mode.clone(),
            mcp_configs: vec![],
            no_persist: true,
            session_id: None,
            // A short summary, without tools: no multi-agent workflow.
            ultracode: false,
            add_dirs: vec![],
        };
        let launch = Launch::Fork {
            parent_session_id: child.session_id.clone(),
            at_uuid: at,
        };
        let mut live = self
            .agent(&child.backend)?
            .launch(Path::new(&child.cwd), launch, opts)
            .await?;
        live.control.send_user(BRING_BACK_PROMPT)?;
        let result = tokio::time::timeout(Duration::from_secs(300), async {
            let mut text = String::new();
            while let Some(ev) = live.events.recv().await {
                match ev {
                    AgentEvent::TextDelta { text: t, .. } => text.push_str(&t),
                    AgentEvent::PermissionRequest { request_id, .. } => {
                        let _ = live.control.answer_permission(
                            &request_id,
                            PermissionAnswer::Deny {
                                message: "Summarize from what you already know; do not use tools."
                                    .into(),
                            },
                        );
                    }
                    AgentEvent::TurnComplete {
                        is_error, result, ..
                    } => {
                        if is_error {
                            anyhow::bail!(
                                "{}",
                                result.unwrap_or_else(|| "summary turn failed".into())
                            );
                        }
                        return Ok(result.filter(|r| !r.trim().is_empty()).unwrap_or(text));
                    }
                    AgentEvent::Exited { code, stderr_tail } => {
                        anyhow::bail!("the agent exited ({code:?}): {stderr_tail}")
                    }
                    _ => {}
                }
            }
            anyhow::bail!("no result")
        })
        .await
        .context("summary timed out")?;
        live.control.shutdown();
        Ok(result?.trim().to_string())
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
    fn context_is_char_safe() {
        let s = "ééé hello wörld ééé";
        let start = s.find("hello").unwrap();
        let end = start + "hello wörld".len();
        let (b, a) = context(s, start, end);
        assert_eq!(b, "ééé ");
        assert_eq!(a, " ééé");
    }
}
