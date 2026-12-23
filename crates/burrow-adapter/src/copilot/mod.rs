//! GitHub Copilot CLI adapter: drives the unmodified `copilot` binary as an
//! Agent Client Protocol server (`copilot --acp`, [`acp`]) and reads its
//! session store `<COPILOT_HOME>/session-state/<id>/events.jsonl`
//! ([`events`]).
//!
//! What maps how (see also `docs/COPILOT.md`):
//! * New session: `session/new`; the id comes back from the CLI and reaches
//!   the daemon as [`crate::AgentEvent::SessionIdAssigned`].
//! * Resume: `session/load` (its replay of the history is skipped).
//! * Fork at a record: ACP has none, so the adapter writes the fork's folder
//!   itself, as Copilot's own `/fork` does ([`fork`]), then loads it.
//! * Model and effort: `session/set_config_option` (`model`,
//!   `reasoning_effort`), at launch and live.
//! * A thread's permission mode holds Copilot's two settings
//!   (`burrow_protocol::backends::copilot_mode`): the agent mode (`agent`,
//!   `plan`, `autopilot`: the ACP session mode) and the permissions
//!   (`burrow_protocol::backends::permission_modes("copilot")`, Copilot's
//!   `allow_all`): `inherit` leaves Copilot's settings alone; `manual` asks
//!   through Burrow (Copilot itself lets read-only commands through);
//!   `assisted` lets Copilot's LLM review approve what it judges safe
//!   (`allow_all: auto`, since Copilot 1.0.118); `allow-all` approves
//!   everything. Older threads may hold `accept-edits`: Burrow approves edit
//!   requests and asks for the rest. See [`permissions`].
//!
//! Like the Claude adapter, this never reads or proxies the user's GitHub
//! token: it only runs the binary with the user's own sign-in.

pub mod acp;
pub mod events;
pub mod fork;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::claude::incremental::IncrementalReader;
use crate::claude::transcript::ParsedSession;
use crate::{AgentAdapter, BackendStatus, Launch, LiveSession, RunOpts, SessionSummary};
use burrow_protocol::Message;
use events::{EventLines, Workspace, parse_workspace, prompt_title};

/// A file as it was when summarized (inode, size, mtime): a cached summary
/// is valid while this is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    ino: u64,
    size: u64,
    mtime_ns: i128,
}

impl FileStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(meta);
        #[cfg(not(unix))]
        let ino = 0;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128);
        Self {
            ino,
            size: meta.len(),
            mtime_ns,
        }
    }
}

/// The backend name in Burrow's threads and protocol.
pub const BACKEND: &str = "copilot";

/// Oldest `copilot` this was checked against (ACP with `session/load` and
/// `session/set_config_option`).
pub const MIN_VERSION: (u32, u32, u32) = (1, 0, 100);

/// Shown when `copilot` isn't signed in.
pub const SIGN_IN_PROBLEM: &str = "The GitHub Copilot CLI isn't signed in, so Burrow can't run Copilot turns. Run `copilot login` in a terminal (or start `copilot` and type /login), then send your message again.";

#[derive(Debug, Clone)]
pub struct CopilotConfig {
    /// `copilot` binary (`BURROW_COPILOT_BIN`, else `copilot` on PATH, else
    /// the copy `gh copilot` downloads).
    pub bin: PathBuf,
    /// Overrides `$COPILOT_HOME` / `~/.copilot` for the store, and is passed
    /// to the child as `COPILOT_HOME`.
    pub home: Option<PathBuf>,
    /// Extra environment for the child.
    pub extra_env: Vec<(String, String)>,
}

impl Default for CopilotConfig {
    fn default() -> Self {
        Self {
            bin: std::env::var_os("BURROW_COPILOT_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(default_bin),
            home: None,
            extra_env: Vec::new(),
        }
    }
}

/// `copilot` on PATH, else the copy `gh copilot` downloads
/// (`~/.local/share/gh/copilot/copilot`), else the bare name.
fn default_bin() -> PathBuf {
    if let Some(p) = which("copilot") {
        return p;
    }
    if let Some(d) = dirs::data_dir() {
        let gh = d.join("gh").join("copilot").join("copilot");
        if gh.is_file() {
            return gh;
        }
    }
    PathBuf::from("copilot")
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// "GitHub Copilot CLI 1.0.109." → (1, 0, 109).
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    crate::claude::parse_version(s)
}

/// A session's list entry, cached with the state of its files.
struct CachedEntry {
    events: FileStamp,
    workspace: Option<FileStamp>,
    summary: SessionSummary,
}

pub struct CopilotAdapter {
    pub cfg: CopilotConfig,
    reader: std::sync::Arc<IncrementalReader<EventLines>>,
    summaries: Mutex<HashMap<PathBuf, CachedEntry>>,
}

impl CopilotAdapter {
    pub fn new(mut cfg: CopilotConfig) -> Self {
        if cfg.bin.components().count() > 1
            && let Ok(abs) = std::fs::canonicalize(&cfg.bin)
        {
            cfg.bin = abs;
        }
        Self {
            cfg,
            reader: Default::default(),
            summaries: Mutex::new(HashMap::new()),
        }
    }

    pub fn home(&self) -> PathBuf {
        if let Some(d) = &self.cfg.home {
            return d.clone();
        }
        if let Some(d) = std::env::var_os("COPILOT_HOME").filter(|d| !d.is_empty()) {
            return PathBuf::from(d);
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".copilot")
    }

    /// `<home>/session-state`: one folder per session.
    pub fn sessions_dir(&self) -> PathBuf {
        self.home().join("session-state")
    }

    fn is_valid_session_id(id: &str) -> bool {
        (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }

    fn base_command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.cfg.bin);
        if let Some(h) = &self.cfg.home {
            cmd.env("COPILOT_HOME", h);
        }
        for (k, v) in &self.cfg.extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Arguments of `copilot --acp` for a launch. MCP servers go in as
    /// `--additional-mcp-config @file`: Copilot reads Claude Code's
    /// `{"mcpServers": …}` files as they are, while 1.0.109 ignores the
    /// servers ACP's `session/new` passes (checked: it never starts them).
    pub fn args(&self, opts: &RunOpts) -> Vec<String> {
        // No `--no-ask-user`: `ask_user` questions come as forms
        // (`elicitation/create`, [`crate::acp_form`]).
        let mut a: Vec<String> = ["--acp", "--no-auto-update"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        for d in &opts.add_dirs {
            a.extend(["--add-dir".into(), d.to_string_lossy().into_owned()]);
        }
        for c in &opts.mcp_configs {
            a.extend([
                "--additional-mcp-config".into(),
                format!("@{}", c.to_string_lossy()),
            ]);
        }
        a
    }

    async fn run_capture(&self, args: &[&str]) -> Option<(bool, String)> {
        let mut cmd = self.base_command();
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(20), cmd.output())
            .await
            .ok()?
            .ok()?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Some((out.status.success(), text))
    }

    /// Whether the CLI has a sign-in to use: a token in the environment, a
    /// model provider of the user's own, or a signed-in user in its
    /// `config.json`. `None` when that can't be told.
    pub fn signed_in(&self) -> Option<bool> {
        let env = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        if [
            "COPILOT_GITHUB_TOKEN",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "COPILOT_PROVIDER_BASE_URL",
        ]
        .iter()
        .any(|k| env(k))
        {
            return Some(true);
        }
        let raw = std::fs::read_to_string(self.home().join("config.json")).ok()?;
        // JSON with `//` comment lines.
        let json: String = raw
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let v: Value = serde_json::from_str(&json).ok()?;
        Some(
            v.get("lastLoggedInUser")
                .is_some_and(|u| u.is_object() || u.is_string()),
        )
    }

    fn workspace(dir: &Path) -> Workspace {
        std::fs::read_to_string(dir.join("workspace.yaml"))
            .map(|r| parse_workspace(&r))
            .unwrap_or_default()
    }

    /// Every session with its title, folder, last activity and prompt count,
    /// newest first (blocking: it reads the event files that changed since
    /// the last scan, only their new lines when they grew).
    pub fn scan_sessions(&self) -> Vec<SessionSummary> {
        let dir = self.sessions_dir();
        let mut found: Vec<PathBuf> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let events = e.path().join("events.jsonl");
                if Self::is_valid_session_id(&name) && events.is_file() {
                    found.push(events);
                }
            }
        }
        let mut cache = self.summaries.lock().unwrap();
        cache.retain(|p, _| found.contains(p));
        let mut out = Vec::new();
        for events in found {
            let Ok(meta) = std::fs::metadata(&events) else {
                continue;
            };
            let stamp = FileStamp::of(&meta);
            let session_dir = events.parent().unwrap().to_path_buf();
            let ws_stamp = std::fs::metadata(session_dir.join("workspace.yaml"))
                .ok()
                .map(|m| FileStamp::of(&m));
            if let Some(c) = cache.get(&events)
                && c.events == stamp
                && c.workspace == ws_stamp
            {
                out.push(c.summary.clone());
                continue;
            }
            let ws = Self::workspace(&session_dir);
            if ws.client_name.as_deref() == Some(fork::THROWAWAY_CLIENT) {
                continue;
            }
            let Ok(parsed) = self.reader.parse(&events) else {
                continue;
            };
            // A run naming a conversation, about to be deleted.
            if is_title_run(&parsed) {
                continue;
            }
            let summary = summarize(&session_dir, &events, &parsed, &ws);
            cache.insert(
                events,
                CachedEntry {
                    events: stamp,
                    workspace: ws_stamp,
                    summary: summary.clone(),
                },
            );
            out.push(summary);
        }
        out.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        out
    }

    /// The session a path under [`Self::sessions_dir`] belongs to, when a
    /// change there can change its transcript or title
    /// (`<id>/events.jsonl`, `<id>/workspace.yaml`).
    pub fn session_of_path(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(self.sessions_dir()).ok()?;
        let mut parts = rel.components();
        let id = parts.next()?.as_os_str().to_string_lossy().into_owned();
        let file = parts.next()?.as_os_str().to_string_lossy().into_owned();
        (parts.next().is_none()
            && Self::is_valid_session_id(&id)
            && (file == "events.jsonl" || file == "workspace.yaml"))
            .then_some(id)
    }
}

/// The model for one-off questions: naming and filing conversations.
pub const TITLE_MODEL: &str = "claude-haiku-5.5";

/// `copilot -p` for a one-off question: the prompt, only the answer
/// printed, no questions back.
pub fn ask_args(prompt: &str, model: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-p".into(),
        prompt.into(),
        "-s".into(),
        "--no-auto-update".into(),
        "--no-ask-user".into(),
    ];
    if let Some(m) = model {
        a.extend(["--model".into(), m.into()]);
    }
    a
}

/// Copilot's to-do list: the `todos` table of the session's own SQLite
/// database (`<session>/session.db`), which its `sql` tool keeps
/// (`id`, `title`, `status`: pending, in_progress, done, blocked), in the
/// order the todos were made. `None` without one, or while it's empty.
fn todos(dir: &Path) -> Option<Vec<burrow_protocol::PlanStep>> {
    let db = dir.join("session.db");
    if !db.is_file() {
        return None;
    }
    let c = rusqlite::Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let mut q = c
        .prepare("SELECT title, status FROM todos ORDER BY created_at, rowid")
        .ok()?;
    let rows = q
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .ok()?;
    let plan: Vec<_> = rows
        .flatten()
        .filter_map(|(title, status)| {
            let status = crate::plan::status(status.as_deref().unwrap_or("pending"))?;
            let text = title.trim();
            (!text.is_empty()).then(|| burrow_protocol::PlanStep {
                text: text.to_string(),
                status,
                active: None,
            })
        })
        .collect();
    (!plan.is_empty()).then_some(plan)
}

/// A session Burrow made for a one-off question ([`crate::title::is_own`]).
fn is_title_run(parsed: &ParsedSession) -> bool {
    parsed.title.as_deref().is_some_and(crate::title::is_own)
}

/// The list entry of one session.
fn summarize(dir: &Path, events: &Path, parsed: &ParsedSession, ws: &Workspace) -> SessionSummary {
    let session_id = ws
        .id
        .clone()
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    SessionSummary {
        session_id,
        cwd: ws
            .cwd
            .clone()
            .or_else(|| parsed.cwd.clone())
            .unwrap_or_default(),
        title: title_of(parsed, ws).unwrap_or_else(|| "Untitled".into()),
        updated_at: parsed.updated_at.max(ws.updated_at.unwrap_or(0)),
        message_count: parsed.prompt_count() as u32,
        path: events.to_path_buf(),
    }
}

/// A session's title: its name when the user gave one, else its first
/// prompt (Copilot names sessions after it too, untrimmed).
fn title_of(parsed: &ParsedSession, ws: &Workspace) -> Option<String> {
    let named = ws.name.as_deref().map(prompt_title);
    if ws.user_named {
        named.or_else(|| parsed.title.clone())
    } else {
        parsed.title.clone().or(named)
    }
}

/// What a thread's permission mode asks of Copilot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Permissions {
    /// `allow_all` (`off`, `auto`, `on`); `None`: as the session or
    /// settings have it.
    pub allow_all: Option<&'static str>,
    /// The session mode to set; `None`: as it is.
    pub mode: Option<&'static str>,
    /// Burrow approves edit requests itself.
    pub accept_edits: bool,
}

/// A thread's permission mode: Copilot's agent mode and permissions
/// (`burrow_protocol::backends::copilot_mode`). Claude Code's names, which
/// a thread may carry from older versions or a client that sends them,
/// mean their nearest Copilot permissions; anything unknown asks.
pub fn permissions(value: Option<&str>) -> Permissions {
    let (agent_mode, perms) = burrow_protocol::backends::split_copilot_mode(value.unwrap_or(""));
    let mode = match agent_mode {
        "plan" => acp::MODE_PLAN,
        "autopilot" => acp::MODE_AUTOPILOT,
        _ => acp::MODE_AGENT,
    };
    let (allow_all, accept_edits) = match perms {
        // As Copilot has it (under Autopilot: on, which Autopilot sets).
        "" | "inherit" => (None, false),
        "allow-all" | "bypassPermissions" | "dontAsk" => (Some("on"), false),
        // Claude Code's auto mode is a classifier too.
        "assisted" | "auto" => (Some("auto"), false),
        "accept-edits" | "acceptEdits" => (Some("off"), true),
        // "manual"; Claude Code's "default" and "plan".
        _ => (Some("off"), false),
    };
    if agent_mode == "agent" && allow_all.is_none() {
        // "Copilot's default": nothing is set.
        return Permissions::default();
    }
    Permissions {
        allow_all,
        mode: Some(mode),
        accept_edits,
    }
}

#[async_trait]
impl AgentAdapter for CopilotAdapter {
    fn backend(&self) -> &'static str {
        BACKEND
    }

    async fn check(&self) -> BackendStatus {
        let mut st = BackendStatus {
            version: None,
            version_ok: false,
            missing_flags: vec![],
            logged_in: None,
            problems: vec![],
        };
        match self.run_capture(&["--version"]).await {
            Some((true, out)) => {
                let first = out.lines().next().unwrap_or("").trim().to_string();
                let v = parse_version(&first);
                st.version = Some(first.clone());
                st.version_ok = v.is_some_and(|v| v >= MIN_VERSION);
                if !st.version_ok {
                    st.problems.push(format!(
                        "copilot {first} is too old; Burrow needs >= {}.{}.{} (run `copilot update`)",
                        MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
                    ));
                }
            }
            _ => st.problems.push(format!(
                "could not run `{} --version`; install the GitHub Copilot CLI (`npm install -g @github/copilot`, or `gh copilot`) or set BURROW_COPILOT_BIN",
                self.cfg.bin.display()
            )),
        }
        if st.version.is_some()
            && let Some((_, help)) = self.run_capture(&["--help"]).await
            && !help.contains("--acp")
        {
            st.missing_flags.push("--acp".into());
            st.problems
                .push("this copilot has no --acp (Agent Client Protocol) mode".into());
        }
        st.logged_in = self.signed_in();
        if st.logged_in == Some(false) {
            st.problems.push(SIGN_IN_PROBLEM.into());
        }
        st
    }

    async fn list_sessions(&self) -> anyhow::Result<Vec<SessionSummary>> {
        Ok(self.scan_sessions())
    }

    /// `copilot -p` on [`TITLE_MODEL`] (on its default model when that one
    /// is refused). Copilot keeps every session, so the one this made is
    /// deleted afterwards; until then the scan skips it.
    async fn ask(&self, _instructions: &str, prompt: &str) -> anyhow::Result<String> {
        let dir = self.sessions_dir();
        let before: std::collections::HashSet<std::ffi::OsString> = std::fs::read_dir(&dir)
            .map(|rd| rd.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        let run = |model: Option<&str>| {
            let mut cmd = self.base_command();
            cmd.args(ask_args(prompt, model))
                .current_dir(std::env::temp_dir());
            crate::title::run(cmd, "")
        };
        let out = match run(Some(TITLE_MODEL)).await {
            Ok(t) => Ok(t),
            Err(e) => {
                tracing::debug!("copilot title on {TITLE_MODEL}: {e:#}; trying its default model");
                run(None).await
            }
        };
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if before.contains(&e.file_name()) {
                    continue;
                }
                let mine =
                    std::fs::read_to_string(e.path().join("events.jsonl")).is_ok_and(|raw| {
                        use crate::title::{FILING_MARKER, GIST_MARKER, MARKER, STATUS_MARKER};
                        [MARKER, FILING_MARKER, STATUS_MARKER, GIST_MARKER]
                            .iter()
                            .any(|m| raw.contains(m))
                    });
                if mine && let Err(err) = std::fs::remove_dir_all(e.path()) {
                    tracing::warn!("deleting title session {}: {err}", e.path().display());
                }
            }
        }
        out
    }

    fn locate(&self, session_id: &str, _cwd_hint: Option<&Path>) -> Option<PathBuf> {
        if !Self::is_valid_session_id(session_id) {
            return None;
        }
        let p = self.sessions_dir().join(session_id).join("events.jsonl");
        p.is_file().then_some(p)
    }

    async fn read_session(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
    ) -> anyhow::Result<ParsedSession> {
        let path = self.locate(session_id, cwd_hint).ok_or_else(|| {
            anyhow::anyhow!(
                "Copilot session {session_id} not found in {}",
                self.sessions_dir().display()
            )
        })?;
        let dir = path.parent().unwrap().to_path_buf();
        let reader = self.reader.clone();
        let (mut parsed, ws) = tokio::task::spawn_blocking(move || {
            reader.parse(&path).map(|mut p| {
                p.plan = todos(&dir);
                (p, Self::workspace(&dir))
            })
        })
        .await??;
        parsed.title = title_of(&parsed, &ws);
        if parsed.cwd.is_none() {
            parsed.cwd = ws.cwd;
        }
        Ok(parsed)
    }

    async fn read_subagent(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
        agent_id: &str,
    ) -> anyhow::Result<Vec<Message>> {
        let path = self
            .locate(session_id, cwd_hint)
            .ok_or_else(|| anyhow::anyhow!("Copilot session {session_id} not found"))?;
        let agent_id = agent_id.to_string();
        tokio::task::spawn_blocking(move || {
            let raw = std::fs::read_to_string(&path)?;
            Ok(events::messages(&events::parse_agent_str(&raw, &agent_id)))
        })
        .await?
    }

    async fn launch(
        &self,
        cwd: &Path,
        launch: Launch,
        opts: RunOpts,
    ) -> anyhow::Result<LiveSession> {
        let (open, delete_on_exit) = match &launch {
            Launch::New => (acp::Open::New, None),
            Launch::Resume { session_id } => (acp::Open::Load(session_id.clone()), None),
            Launch::Fork {
                parent_session_id,
                at_uuid,
            } => {
                let new_id = opts
                    .session_id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let state = self.sessions_dir();
                let (p, a, n) = (parent_session_id.clone(), at_uuid.clone(), new_id.clone());
                let client = if opts.no_persist {
                    fork::THROWAWAY_CLIENT
                } else {
                    fork::CLIENT
                };
                let dir = tokio::task::spawn_blocking(move || {
                    fork::write_fork(&state, &p, &a, &n, client)
                })
                .await??;
                (acp::Open::Load(new_id), opts.no_persist.then_some(dir))
            }
        };
        let perms = permissions(opts.permission_mode.as_deref());
        let mut cmd = self.base_command();
        let args = self.args(&opts);
        tracing::debug!(bin = %self.cfg.bin.display(), ?args, cwd = %cwd.display(), ?launch, "launching copilot");
        cmd.args(&args);
        let plan_ = acp::LaunchPlan {
            cmd,
            cwd: cwd.to_path_buf(),
            open,
            mcp_servers: Vec::new(),
            options: acp::SessionOptions {
                model: opts.model.clone(),
                effort: opts.effort.clone(),
                allow_all: perms.allow_all,
                mode: perms.mode.map(str::to_string),
                accept_edits: perms.accept_edits,
            },
            delete_on_exit: delete_on_exit.clone(),
        };
        let r = acp::launch(plan_).await;
        if r.is_err()
            && let Some(dir) = delete_on_exit
        {
            let _ = std::fs::remove_dir_all(dir);
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_todos_table_is_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(todos(dir.path()), None);
        let c = rusqlite::Connection::open(dir.path().join("session.db")).unwrap();
        // Copilot 1.0.118's table.
        c.execute_batch(
            "CREATE TABLE todos (
                id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT,
                status TEXT DEFAULT 'pending' CHECK(status IN ('pending', 'in_progress', 'done', 'blocked')),
                created_at TEXT DEFAULT (datetime('now')), updated_at TEXT DEFAULT (datetime('now')));",
        )
        .unwrap();
        assert_eq!(todos(dir.path()), None, "empty");
        c.execute_batch(
            "INSERT INTO todos (id, title, status, created_at) VALUES
               ('b', 'Implement', 'in_progress', '2026-12-22 10:00:01'),
               ('a', 'Analyse', 'done', '2026-12-22 10:00:00'),
               ('c', 'Ship', 'blocked', '2026-12-22 10:00:02');",
        )
        .unwrap();
        drop(c);
        let plan = todos(dir.path()).unwrap();
        let got: Vec<_> = plan.iter().map(|s| (s.text.as_str(), s.status)).collect();
        use burrow_protocol::PlanStatus::*;
        assert_eq!(
            got,
            [
                ("Analyse", Completed),
                ("Implement", InProgress),
                ("Ship", Pending)
            ]
        );
    }

    #[test]
    fn version_and_permission_modes() {
        assert_eq!(
            parse_version("GitHub Copilot CLI 1.0.109."),
            Some((1, 0, 109))
        );
        assert!(parse_version("GitHub Copilot CLI 1.0.109.").unwrap() >= MIN_VERSION);
        use burrow_protocol::backends;
        let p = |m| permissions(Some(m));
        let want = |allow_all, mode, accept_edits| Permissions {
            allow_all,
            mode: Some(mode),
            accept_edits,
        };
        // Every pair the UIs offer.
        for (m, _) in backends::COPILOT_AGENT_MODES {
            let mode = match *m {
                "agent" => acp::MODE_AGENT,
                "plan" => acp::MODE_PLAN,
                "autopilot" => acp::MODE_AUTOPILOT,
                other => panic!("no test for agent mode {other}"),
            };
            for (perm, _) in backends::permission_modes(backends::COPILOT) {
                let expected = match *perm {
                    "inherit" if *m == "agent" => Permissions::default(),
                    "inherit" => want(None, mode, false),
                    "manual" => want(Some("off"), mode, false),
                    "assisted" => want(Some("auto"), mode, false),
                    "allow-all" => want(Some("on"), mode, false),
                    other => panic!("no test for Copilot permissions {other}"),
                };
                let value = backends::copilot_mode(m, perm);
                assert_eq!(permissions(Some(&value)), expected, "{value}");
            }
        }
        assert_eq!(permissions(None), Permissions::default());
        // Values from before the split.
        assert_eq!(p("plan"), want(Some("off"), acp::MODE_PLAN, false));
        assert_eq!(p("autopilot"), want(Some("on"), acp::MODE_AUTOPILOT, false));
        assert_eq!(p("accept-edits"), want(Some("off"), acp::MODE_AGENT, true));
        // Claude Code's names map to their nearest Copilot permissions.
        assert_eq!(p("bypassPermissions"), p("allow-all"));
        assert_eq!(p("acceptEdits"), p("accept-edits"));
        assert_eq!(p("auto"), p("assisted"));
        assert_eq!(p("default"), p("manual"));
    }

    #[test]
    fn args() {
        let a = CopilotAdapter::new(CopilotConfig {
            bin: "copilot".into(),
            ..Default::default()
        });
        let args = a.args(&RunOpts {
            add_dirs: vec!["/data/uploads".into()],
            mcp_configs: vec!["/data/mcp/T.json".into()],
            ..Default::default()
        });
        assert_eq!(
            args.join(" "),
            "--acp --no-auto-update --add-dir /data/uploads --additional-mcp-config @/data/mcp/T.json"
        );
    }

    #[tokio::test]
    async fn store_listing_and_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let a = CopilotAdapter::new(CopilotConfig {
            bin: "copilot".into(),
            home: Some(tmp.path().to_path_buf()),
            extra_env: vec![],
        });
        let id = "0d212036-3690-49d0-9bff-0be9a147847b";
        let dir = a.sessions_dir().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("events.jsonl"), events::tests::sample()).unwrap();
        std::fs::write(
            dir.join("workspace.yaml"),
            format!("id: {id}\ncwd: /w/p/\nname: My chat\nuser_named: true\n"),
        )
        .unwrap();
        // Not sessions: a stray file, a folder without events.
        std::fs::create_dir_all(a.sessions_dir().join("not-a-session-dir!")).unwrap();
        std::fs::create_dir_all(a.sessions_dir().join("11111111-2222")).unwrap();
        let list = a.scan_sessions();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].session_id, id);
        assert_eq!(list[0].cwd, "/w/p");
        assert_eq!(list[0].title, "My chat");
        assert_eq!(list[0].message_count, 2);
        // Cached until a file changes.
        assert_eq!(a.scan_sessions(), list);
        std::fs::write(
            dir.join("workspace.yaml"),
            format!("id: {id}\ncwd: /w/p/\nname: Renamed chat\nuser_named: true\n"),
        )
        .unwrap();
        assert_eq!(a.scan_sessions()[0].title, "Renamed chat");

        let p = a.read_session(id, None).await.unwrap();
        assert_eq!(p.title.as_deref(), Some("Renamed chat"));
        assert_eq!(p.chain.len(), 7);
        assert!(a.locate("nope", None).is_none());
        assert_eq!(
            a.session_of_path(&dir.join("events.jsonl")).as_deref(),
            Some(id)
        );
        assert_eq!(a.session_of_path(&dir.join("session.db")), None);
        assert_eq!(a.session_of_path(&dir.join("files/x/events.jsonl")), None);
    }
}
