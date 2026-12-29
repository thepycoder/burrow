//! Google Antigravity CLI adapter: drives the unmodified `agy` binary as an
//! Agent Client Protocol server (`agy acp`, [`acp`]) and reads the
//! conversation logs its engine writes,
//! `<GEMINI_HOME>/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl`
//! ([`transcript`]).
//!
//! What maps how (see also `docs/ANTIGRAVITY.md`):
//! * New conversation: `session/new`; the id comes back from the CLI and
//!   reaches the daemon as [`crate::AgentEvent::SessionIdAssigned`].
//! * Resume: `session/load` (its replay of the history is skipped).
//! * Branch: `session/fork` (1.5.23+), with `_meta.jetbrains.air.fork`
//!   (`messageId: "step-<n>"`, 1.5.28+) to branch after any finished turn.
//! * Model: the `model` config option, or `session/set_model`; effort: the
//!   `thought_level` config option.
//! * Permission mode: the session mode (`default`, `accept-edits`, `auto`,
//!   `plan`), or as the CLI's settings have it (`inherit`).
//!
//! Like the other adapters, this never reads or proxies the user's Google
//! credentials: it only runs the binary with the user's own sign-in.

pub mod acp;
pub mod subagents;
pub mod tools;
pub mod transcript;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::claude::transcript::{ParsedSession, RecKind};
use crate::{AgentAdapter, BackendStatus, Launch, LiveSession, RunOpts, SessionSummary};

/// The backend name in Burrow's threads and protocol.
pub const BACKEND: &str = "antigravity";

/// Oldest `agy` this works with: tools named in ACP updates (1.5.19).
/// Branching needs `session/fork` (1.5.23); branching from an earlier turn
/// needs per-turn `session/fork` (1.5.28).
pub const MIN_VERSION: (u32, u32, u32) = (1, 5, 19);

/// Oldest `agy` that supports per-turn `session/fork` via
/// `_meta.jetbrains.air.fork` (`messageId: "step-<n>"`).
pub const PER_TURN_FORK_VERSION: (u32, u32, u32) = (1, 5, 28);

/// The CLI's app data folder under the Gemini home.
pub const APP_DIR: &str = "antigravity-cli";

/// Shown when a turn fails for want of a sign-in.
pub const SIGN_IN_PROBLEM: &str = "The Antigravity CLI isn't signed in, so Burrow can't run Antigravity turns. Run `agy` in a terminal and sign in (or `agy acp --login` on a machine without a browser), then send your message again.";

/// How long a `session/list` run may take.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// How often the conversation list is asked for again while some
/// conversation's folder is unknown.
const LIST_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct AntigravityConfig {
    /// `agy` binary (`BURROW_AGY_BIN`, else `agy` on PATH, else
    /// `~/.local/bin/agy`, where its installer puts it).
    pub bin: PathBuf,
    /// Overrides `$GEMINI_HOME` / `~/.gemini`; passed to the child as
    /// `--gemini-dir`.
    pub home: Option<PathBuf>,
    /// Extra environment for the child.
    pub extra_env: Vec<(String, String)>,
}

impl Default for AntigravityConfig {
    fn default() -> Self {
        Self {
            bin: std::env::var_os("BURROW_AGY_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(default_bin),
            home: None,
            extra_env: Vec::new(),
        }
    }
}

fn default_bin() -> PathBuf {
    if let Some(path) = std::env::var_os("PATH")
        && let Some(p) = std::env::split_paths(&path)
            .map(|d| d.join("agy"))
            .find(|p| p.is_file())
    {
        return p;
    }
    if let Some(h) = dirs::home_dir() {
        let p = h.join(".local").join("bin").join("agy");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("agy")
}

/// "agy 1.5.26" or "Antigravity CLI v1.5.26" → (1, 5, 26).
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    s.split(|c: char| c.is_whitespace() || c == 'v')
        .find_map(|w| crate::claude::parse_version(w.trim_end_matches(['.', ','])))
}

/// A file as it was when summarized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    mtime_ns: i128,
}

impl FileStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128);
        Self {
            size: meta.len(),
            mtime_ns,
        }
    }
}

/// What the CLI's `session/list` says of a conversation.
#[derive(Debug, Clone, Default, PartialEq)]
struct Listed {
    cwd: String,
    title: Option<String>,
}

#[derive(Default)]
struct Catalog {
    /// By conversation id.
    listed: HashMap<String, Listed>,
    last_list: Option<Instant>,
}

#[derive(Clone)]
pub struct AntigravityAdapter {
    pub cfg: AntigravityConfig,
    summaries: Arc<Mutex<HashMap<PathBuf, (FileStamp, SessionSummary)>>>,
    catalog: Arc<Mutex<Catalog>>,
    /// Folders of conversations Burrow opened, by id: known before the CLI
    /// lists them.
    cwds: Arc<Mutex<HashMap<String, String>>>,
    /// Throwaway forks (bring-back's summary) still running: deleted when
    /// their process exits, and never listed.
    throwaway: Arc<Mutex<HashSet<String>>>,
}

impl AntigravityAdapter {
    pub fn new(mut cfg: AntigravityConfig) -> Self {
        if cfg.bin.components().count() > 1
            && let Ok(abs) = std::fs::canonicalize(&cfg.bin)
        {
            cfg.bin = abs;
        }
        Self {
            cfg,
            summaries: Default::default(),
            catalog: Default::default(),
            cwds: Default::default(),
            throwaway: Default::default(),
        }
    }

    /// The Gemini home (`~/.gemini`).
    pub fn home(&self) -> PathBuf {
        if let Some(d) = &self.cfg.home {
            return d.clone();
        }
        if let Some(d) = std::env::var_os("GEMINI_HOME").filter(|d| !d.is_empty()) {
            return PathBuf::from(d);
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".gemini")
    }

    /// The CLI's app data folder.
    pub fn app_dir(&self) -> PathBuf {
        self.home().join(APP_DIR)
    }

    /// `<app>/brain`: one folder per conversation.
    pub fn brain_dir(&self) -> PathBuf {
        self.app_dir().join("brain")
    }

    fn is_valid_id(id: &str) -> bool {
        (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }

    /// A conversation's log.
    pub fn transcript_path(&self, id: &str) -> PathBuf {
        self.brain_dir()
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl")
    }

    /// The conversation a changed path belongs to, when it is a log.
    pub fn session_of_path(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(self.brain_dir()).ok()?;
        let parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        match parts.as_slice() {
            [id, sys, logs, file]
                if sys == ".system_generated"
                    && logs == "logs"
                    && file == "transcript_full.jsonl"
                    && Self::is_valid_id(id) =>
            {
                Some(id.clone())
            }
            _ => None,
        }
    }

    fn base_command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.cfg.bin);
        for (k, v) in &self.cfg.extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Arguments of `agy acp`.
    pub fn acp_args(&self) -> Vec<String> {
        let mut a = vec!["acp".to_string()];
        if let Some(h) = &self.cfg.home {
            a.extend(["--gemini-dir".into(), h.to_string_lossy().into_owned()]);
        }
        a
    }

    async fn run_capture(&self, args: &[&str]) -> Option<(bool, String)> {
        let mut cmd = self.base_command();
        cmd.args(args)
            .env("AGY_NO_UPDATE", "1")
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

    /// The conversations the CLI lists over ACP (`session/list`, every
    /// page), with their folders and titles. Blocking.
    fn list_over_acp(&self) -> anyhow::Result<HashMap<String, Listed>> {
        let mut child = std::process::Command::new(&self.cfg.bin)
            .args(self.acp_args())
            .envs(self.cfg.extra_env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .current_dir(std::env::temp_dir())
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(line.trim())
                    && v.get("id").is_some()
                    && v.get("method").is_none()
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let deadline = Instant::now() + LIST_TIMEOUT;
        let mut call = |id: u64, method: &str, params: Value| -> anyhow::Result<Value> {
            let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            writeln!(stdin, "{msg}")?;
            stdin.flush()?;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let v = rx
                    .recv_timeout(left)
                    .map_err(|_| anyhow::anyhow!("agy acp did not answer {method}"))?;
                if v.get("id") == Some(&json!(id)) {
                    if let Some(e) = v.get("error") {
                        anyhow::bail!("{method}: {e}");
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        };
        let result = (|| {
            call(
                1,
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": {},
                       "clientInfo": {"name": "burrow", "version": env!("CARGO_PKG_VERSION")}}),
            )?;
            let mut out = HashMap::new();
            let mut cursor: Option<String> = None;
            for page in 0..100u64 {
                let mut params = json!({});
                if let Some(c) = &cursor {
                    params["cursor"] = json!(c);
                }
                let r = call(2 + page, "session/list", params)?;
                for s in r
                    .get("sessions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let (Some(id), Some(cwd)) = (
                        s.get("sessionId").and_then(Value::as_str),
                        s.get("cwd").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    out.insert(
                        id.to_string(),
                        Listed {
                            cwd: cwd.to_string(),
                            title: s
                                .get("title")
                                .and_then(Value::as_str)
                                .filter(|t| !t.trim().is_empty())
                                .map(str::to_string),
                        },
                    );
                }
                cursor = r
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if cursor.is_none() {
                    break;
                }
            }
            Ok(out)
        })();
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        result
    }

    /// The folder and title the CLI lists for each of `ids`, asking it
    /// again (at most every [`LIST_INTERVAL`]) when one is unknown.
    fn listed(&self, ids: &[String]) -> HashMap<String, Listed> {
        let mut cat = self.catalog.lock().unwrap();
        let known = |c: &Catalog| ids.iter().all(|i| c.listed.contains_key(i));
        let due = cat.last_list.is_none_or(|t| t.elapsed() >= LIST_INTERVAL);
        if !known(&cat) && due && crate::installed(&self.cfg.bin) {
            cat.last_list = Some(Instant::now());
            match self.list_over_acp() {
                Ok(l) => cat.listed.extend(l),
                Err(e) => tracing::debug!("antigravity session/list: {e:#}"),
            }
        }
        cat.listed.clone()
    }

    /// Every conversation with a log, newest first (blocking). Those whose
    /// folder is unknown (neither opened by Burrow nor listed by the CLI)
    /// are left out.
    pub fn scan_sessions(&self) -> Vec<SessionSummary> {
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(self.brain_dir()) {
            for e in rd.flatten() {
                let id = e.file_name().to_string_lossy().into_owned();
                if !Self::is_valid_id(&id) || self.throwaway.lock().unwrap().contains(&id) {
                    continue;
                }
                let log = self.transcript_path(&id);
                // A conversation deleted with `agy conversations clean`
                // keeps its log: only those with a database are the CLI's.
                let db = self
                    .app_dir()
                    .join("conversations")
                    .join(format!("{id}.db"));
                if log.is_file() && db.is_file() {
                    found.push((id, log));
                }
            }
        }
        let cwds = self.cwds.lock().unwrap().clone();
        let unknown: Vec<String> = found
            .iter()
            .filter(|(id, _)| !cwds.contains_key(id))
            .map(|(id, _)| id.clone())
            .collect();
        let listed = if unknown.is_empty() {
            HashMap::new()
        } else {
            self.listed(&unknown)
        };
        let mut cache = self.summaries.lock().unwrap();
        cache.retain(|p, _| found.iter().any(|(_, f)| f == p));
        let mut out = Vec::new();
        for (id, log) in found {
            let Some(cwd) = cwds
                .get(&id)
                .cloned()
                .or_else(|| listed.get(&id).map(|l| l.cwd.clone()))
            else {
                continue;
            };
            let Ok(meta) = std::fs::metadata(&log) else {
                continue;
            };
            let stamp = FileStamp::of(&meta);
            if let Some((s, summary)) = cache.get(&log)
                && *s == stamp
                && summary.cwd == cwd
            {
                out.push(summary.clone());
                continue;
            }
            let Ok(parsed) = transcript::parse_file(&log) else {
                continue;
            };
            // A one-off question of ours, about to be deleted.
            if parsed.title.as_deref().is_some_and(crate::title::is_own) {
                continue;
            }
            let title = listed
                .get(&id)
                .and_then(|l| l.title.clone())
                .or_else(|| parsed.title.clone())
                .unwrap_or_else(|| "Untitled".into());
            let summary = SessionSummary {
                session_id: id,
                cwd,
                title,
                updated_at: parsed.updated_at,
                message_count: parsed.prompt_count() as u32,
                path: log.clone(),
            };
            cache.insert(log, (stamp, summary.clone()));
            out.push(summary);
        }
        out.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        out
    }

    /// Deletes a conversation Burrow made for itself, off the executor.
    async fn forget(&self, id: String) {
        let (bin, home, app) = (self.cfg.bin.clone(), self.cfg.home.clone(), self.app_dir());
        let _ = tokio::task::spawn_blocking(move || {
            Self::delete_conversation(&bin, home.as_deref(), &app, &id)
        })
        .await;
    }

    /// Deletes a conversation (a throwaway fork, a naming run): with `agy conversations
    /// clean`, which also drops it from the CLI's indexes, else its files.
    /// Blocking.
    fn delete_conversation(bin: &Path, home: Option<&Path>, app: &Path, id: &str) {
        if !Self::is_valid_id(id) {
            return;
        }
        // `clean` has no flag for another Gemini home: there, the files.
        let cleaned = home.is_none()
            && std::process::Command::new(bin)
                .args(["conversations", "clean", "--yes", id])
                .stdin(std::process::Stdio::null())
                .output()
                .is_ok_and(|o| o.status.success());
        // `clean` leaves the conversation's brain folder (and its log).
        let _ = std::fs::remove_dir_all(app.join("brain").join(id));
        if cleaned {
            return;
        }
        let conv = app.join("conversations");
        for ext in ["db", "db-wal", "db-shm"] {
            let _ = std::fs::remove_file(conv.join(format!("{id}.{ext}")));
        }
    }
}

/// The model for one-off questions: naming and filing conversations.
pub const TITLE_MODEL: &str = "gemini-4-neon";

/// `agy -p` for a one-off question: the prompt, the answer as JSON (it
/// names the conversation the run made, to delete), low effort.
pub fn ask_args(prompt: &str, model: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-p".into(),
        prompt.into(),
        "--output-format".into(),
        "json".into(),
        "--effort".into(),
        "low".into(),
    ];
    if let Some(m) = model {
        a.extend(["--model".into(), m.into()]);
    }
    a
}

/// The reply and the conversation id of an `agy -p --output-format json`
/// run.
pub fn parse_print(out: &str) -> anyhow::Result<(String, Option<String>)> {
    let v: Value = out
        .lines()
        .rev()
        .find_map(|l| {
            serde_json::from_str::<Value>(l.trim())
                .ok()
                .filter(Value::is_object)
        })
        .ok_or_else(|| anyhow::anyhow!("agy printed no JSON result"))?;
    let id = v
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    if v.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        let why = v
            .get("error")
            .map(|e| e.to_string())
            .unwrap_or_else(|| v.to_string());
        anyhow::bail!("agy -p failed: {why}");
    }
    let reply = v
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((reply, id))
}

/// A thread's permission mode as Antigravity's session mode; `None` leaves
/// it as the CLI's settings or the conversation have it. Claude Code's
/// names, which a thread may carry, mean their nearest mode; anything
/// unknown asks.
pub fn session_mode(value: Option<&str>) -> Option<&'static str> {
    match value.unwrap_or("") {
        "" | "inherit" => None,
        "accept-edits" | "acceptEdits" => Some("accept-edits"),
        "auto" | "bypassPermissions" | "dontAsk" | "allow-all" | "full-access" => Some("auto"),
        "plan" => Some("plan"),
        _ => Some("default"),
    }
}

/// The ACP `McpServer`s of Claude Code style config files
/// (`{"mcpServers": {name: {command, args, env}}}`): stdio servers only.
pub fn mcp_servers(files: &[PathBuf]) -> Vec<Value> {
    let mut out = Vec::new();
    for f in files {
        let Some(v) = std::fs::read_to_string(f)
            .ok()
            .and_then(|r| serde_json::from_str::<Value>(&r).ok())
        else {
            tracing::warn!("antigravity: could not read MCP config {}", f.display());
            continue;
        };
        for (name, s) in v
            .get("mcpServers")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let Some(command) = s.get("command").and_then(Value::as_str) else {
                continue;
            };
            let env: Vec<Value> = s
                .get("env")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| v.as_str().map(|v| json!({"name": k, "value": v})))
                .collect();
            out.push(json!({
                "name": name,
                "command": command,
                "args": s.get("args").cloned().unwrap_or_else(|| json!([])),
                "env": env,
            }));
        }
    }
    out
}

/// Maps a record uuid produced by [`transcript`] (`s<n>`, `s<n>:think`,
/// `s<n>:t<k>`) to `agy acp`'s step-keyed `messageId` (`step-<n>`).
pub fn step_message_id(uuid: &str) -> Option<String> {
    let rest = uuid.strip_prefix('s')?;
    let digits = rest.split_once(transcript::PART_SEP).map_or(rest, |(d, _)| d);
    let idx: u64 = digits.parse().ok()?;
    Some(format!("step-{idx}"))
}

/// Where `session/fork` should branch a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkTarget {
    /// Step-keyed `messageId` (`step-<n>`) for per-turn forking (CLI 1.5.28+).
    pub message_id: Option<String>,
    /// Whether the target is before the conversation's last turn (refused on
    /// CLI versions before 1.5.28, which fork whole conversations only).
    pub earlier_turn: bool,
}

/// Resolves fork point `at` in `parsed` for `session/fork`.
pub fn fork_target(parsed: &ParsedSession, at: &str) -> Result<ForkTarget, String> {
    let i = parsed
        .chain
        .iter()
        .position(|r| r.uuid == at)
        .ok_or_else(|| format!("message {at} is not in this conversation"))?;
    let earlier_turn = parsed.chain[i + 1..]
        .iter()
        .any(|r| r.kind == RecKind::UserPrompt);
    let message_id = step_message_id(at);
    if earlier_turn && message_id.is_none() {
        return Err(format!(
            "cannot map fork point {at} to an Antigravity step"
        ));
    }
    Ok(ForkTarget {
        message_id,
        earlier_turn,
    })
}

#[async_trait]
impl AgentAdapter for AntigravityAdapter {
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
                        "agy {first} is too old; Burrow needs >= {}.{}.{} (run `agy update`)",
                        MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
                    ));
                }
            }
            _ => st.problems.push(format!(
                "could not run `{} --version`; install the Antigravity CLI (curl -fsSL https://antigravity.google/cli/install.sh | bash) or set BURROW_AGY_BIN",
                self.cfg.bin.display()
            )),
        }
        if st.version.is_some()
            && let Some((ok, _)) = self.run_capture(&["acp", "--help"]).await
            && !ok
        {
            st.missing_flags.push("acp".into());
            st.problems
                .push("this agy has no `acp` (Agent Client Protocol) command".into());
        }
        st
    }

    /// `agy -p` on [`TITLE_MODEL`] (on the default model when that one is
    /// refused). Print mode keeps a conversation; it is deleted afterwards.
    async fn ask(&self, _instructions: &str, prompt: &str) -> anyhow::Result<String> {
        let run = |model: Option<&'static str>| {
            let mut cmd = self.base_command();
            cmd.args(ask_args(prompt, model))
                .current_dir(std::env::temp_dir());
            async move {
                let out = crate::title::run(cmd, "").await?;
                let (reply, id) = match parse_print(&out) {
                    Ok(r) => r,
                    Err(e) => {
                        // Delete what a failed run made, too.
                        if let Ok(v) = out
                            .lines()
                            .rev()
                            .find_map(|l| serde_json::from_str::<Value>(l).ok())
                            .ok_or(())
                            && let Some(id) = v.get("conversation_id").and_then(Value::as_str)
                        {
                            self.forget(id.to_string()).await;
                        }
                        return Err(e);
                    }
                };
                if let Some(id) = id {
                    self.forget(id).await;
                }
                Ok(reply)
            }
        };
        match run(Some(TITLE_MODEL)).await {
            Ok(t) => Ok(t),
            Err(e) => {
                tracing::debug!("agy title on {TITLE_MODEL}: {e:#}; trying its default model");
                run(None).await
            }
        }
    }

    async fn list_sessions(&self) -> anyhow::Result<Vec<SessionSummary>> {
        // Blocking: it may run `agy acp` to learn the folders.
        let me = self.clone();
        Ok(tokio::task::spawn_blocking(move || me.scan_sessions()).await?)
    }

    fn locate(&self, session_id: &str, _cwd_hint: Option<&Path>) -> Option<PathBuf> {
        if !Self::is_valid_id(session_id) {
            return None;
        }
        let p = self.transcript_path(session_id);
        p.is_file().then_some(p)
    }

    async fn read_session(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
    ) -> anyhow::Result<ParsedSession> {
        let Some(path) = self.locate(session_id, cwd_hint) else {
            // A new conversation before its first step is written.
            if Self::is_valid_id(session_id) && self.brain_dir().join(session_id).is_dir() {
                return Ok(ParsedSession {
                    session_id: Some(session_id.to_string()),
                    cwd: cwd_hint.map(|p| p.to_string_lossy().into_owned()),
                    ..Default::default()
                });
            }
            anyhow::bail!(
                "Antigravity conversation {session_id} not found in {}",
                self.brain_dir().display()
            );
        };
        let mut parsed =
            tokio::task::spawn_blocking(move || transcript::parse_file(&path)).await??;
        parsed.session_id = Some(session_id.to_string());
        parsed.cwd = cwd_hint
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| self.cwds.lock().unwrap().get(session_id).cloned())
            .or_else(|| {
                self.catalog
                    .lock()
                    .unwrap()
                    .listed
                    .get(session_id)
                    .map(|l| l.cwd.clone())
            });
        Ok(parsed)
    }

    /// A subagent's trace is its own conversation's log; `agent_id` must
    /// be one this conversation started.
    async fn read_subagent(
        &self,
        session_id: &str,
        _cwd_hint: Option<&Path>,
        agent_id: &str,
    ) -> anyhow::Result<Vec<burrow_protocol::Message>> {
        let brain = self.brain_dir();
        anyhow::ensure!(
            Self::is_valid_id(session_id)
                && Self::is_valid_id(agent_id)
                && subagents::is_child(&brain, session_id, agent_id),
            "{agent_id} is not a subagent of conversation {session_id}"
        );
        let path = self.transcript_path(agent_id);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let parsed = tokio::task::spawn_blocking(move || transcript::parse_file(&path)).await??;
        Ok(parsed.messages_after(None).unwrap_or_default())
    }

    async fn launch(
        &self,
        cwd: &Path,
        launch: Launch,
        opts: RunOpts,
    ) -> anyhow::Result<LiveSession> {
        let open = match &launch {
            Launch::New => acp::Open::New,
            Launch::Resume { session_id } => acp::Open::Load(session_id.clone()),
            Launch::Fork {
                parent_session_id,
                at_uuid,
            } => {
                let target = if let Some(path) = self.locate(parent_session_id, Some(cwd)) {
                    let parsed = tokio::task::spawn_blocking(move || transcript::parse_file(&path))
                        .await??;
                    fork_target(&parsed, at_uuid).map_err(|e| anyhow::anyhow!(e))?
                } else {
                    ForkTarget {
                        message_id: step_message_id(at_uuid),
                        earlier_turn: false,
                    }
                };
                acp::Open::Fork {
                    parent: parent_session_id.clone(),
                    at_message_id: target.message_id,
                    earlier_turn: target.earlier_turn,
                }
            }
        };
        let on_exit: Option<Box<dyn FnOnce(String) + Send>> = if opts.no_persist {
            let app = self.app_dir();
            let bin = self.cfg.bin.clone();
            let home = self.cfg.home.clone();
            let throwaway = self.throwaway.clone();
            Some(Box::new(move |id: String| {
                AntigravityAdapter::delete_conversation(&bin, home.as_deref(), &app, &id);
                throwaway.lock().unwrap().remove(&id);
            }))
        } else {
            None
        };
        let mut cmd = self.base_command();
        let args = self.acp_args();
        tracing::debug!(bin = %self.cfg.bin.display(), ?args, cwd = %cwd.display(), ?launch, "launching agy");
        cmd.args(&args);
        let plan = acp::LaunchPlan {
            cmd,
            cwd: cwd.to_path_buf(),
            open,
            mcp_servers: mcp_servers(&opts.mcp_configs),
            add_dirs: opts.add_dirs.clone(),
            options: acp::SessionOptions {
                model: opts.model.clone(),
                effort: opts.effort.clone(),
                mode: session_mode(opts.permission_mode.as_deref()).map(str::to_string),
            },
            on_exit,
            brain: Some(self.brain_dir()),
        };
        let live = acp::launch(plan).await?;
        if opts.no_persist {
            self.throwaway
                .lock()
                .unwrap()
                .insert(live.session_id.clone());
        } else {
            self.cwds
                .lock()
                .unwrap()
                .insert(live.session_id.clone(), cwd.to_string_lossy().into_owned());
        }
        Ok(live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("agy 1.5.26"), Some((1, 5, 26)));
        assert_eq!(parse_version("Antigravity CLI v1.5.26"), Some((1, 5, 26)));
        assert!(parse_version("1.5.26").unwrap() >= MIN_VERSION);
        assert!(parse_version("1.5.8").unwrap() < MIN_VERSION);
    }

    #[test]
    fn permission_modes_map_to_session_modes() {
        use burrow_protocol::backends;
        let modes: Vec<Option<&str>> = backends::permission_modes(backends::ANTIGRAVITY)
            .iter()
            .map(|(v, _)| session_mode(Some(v)))
            .collect();
        assert_eq!(
            modes,
            [
                None,
                Some("default"),
                Some("accept-edits"),
                Some("auto"),
                Some("plan")
            ]
        );
        assert_eq!(session_mode(None), None);
        assert_eq!(session_mode(Some("acceptEdits")), Some("accept-edits"));
        assert_eq!(session_mode(Some("weird")), Some("default"));
    }

    #[test]
    fn mcp_configs_become_acp_servers() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("m.json");
        std::fs::write(
            &f,
            r#"{"mcpServers": {"burrow": {"type": "stdio", "command": "/bin/burrowd", "args": ["mcp", "--thread", "t1"], "env": {"A": "b"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            mcp_servers(&[f]),
            vec![
                json!({"name": "burrow", "command": "/bin/burrowd", "args": ["mcp", "--thread", "t1"], "env": [{"name": "A", "value": "b"}]})
            ]
        );
    }

    #[test]
    fn fork_target_maps_steps_and_detects_earlier_turns() {
        let log = concat!(
            r#"{"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>a</USER_REQUEST>"}"#,
            "\n",
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","thinking":"t","content":"A","tool_calls":[{"name":"read_file","args":{"Path":"/x"}}]}"#,
            "\n",
            r#"{"step_index":2,"type":"GENERIC","content":"ok"}"#,
            "\n",
            r#"{"step_index":3,"type":"USER_INPUT","content":"<USER_REQUEST>b</USER_REQUEST>"}"#,
            "\n",
            r#"{"step_index":4,"type":"PLANNER_RESPONSE","content":"B"}"#,
            "\n",
        );
        let p = transcript::parse(log);
        assert_eq!(
            fork_target(&p, "s4"),
            Ok(ForkTarget {
                message_id: Some("step-4".into()),
                earlier_turn: false,
            })
        );
        assert_eq!(
            fork_target(&p, "s3"),
            Ok(ForkTarget {
                message_id: Some("step-3".into()),
                earlier_turn: false,
            })
        );
        assert_eq!(
            fork_target(&p, "s2"),
            Ok(ForkTarget {
                message_id: Some("step-2".into()),
                earlier_turn: true,
            })
        );
        assert_eq!(
            fork_target(&p, "s1"),
            Ok(ForkTarget {
                message_id: Some("step-1".into()),
                earlier_turn: true,
            })
        );
        assert_eq!(
            fork_target(&p, "s1:t0"),
            Ok(ForkTarget {
                message_id: Some("step-1".into()),
                earlier_turn: true,
            })
        );
        assert!(fork_target(&p, "s9").is_err());
    }

    #[test]
    fn print_results() {
        let ok = r#"{"conversation_id":"181948e3-e1a7-472e-ad64-72fd33cfcc11","status":"SUCCESS","response":"tiny title\n","num_turns":1}"#;
        assert_eq!(
            parse_print(&format!(
                "noise
{ok}
"
            ))
            .unwrap(),
            (
                "tiny title\n".to_string(),
                Some("181948e3-e1a7-472e-ad64-72fd33cfcc11".to_string())
            )
        );
        assert!(
            parse_print(r#"{"conversation_id":"x","status":"ERROR","error":"quota"}"#).is_err()
        );
        assert!(parse_print("not json").is_err());
        assert_eq!(
            ask_args("p", Some(TITLE_MODEL)),
            [
                "-p",
                "p",
                "--output-format",
                "json",
                "--effort",
                "low",
                "--model",
                TITLE_MODEL
            ]
        );
    }

    #[test]
    fn store_paths() {
        let a = AntigravityAdapter::new(AntigravityConfig {
            bin: "agy".into(),
            home: Some("/g".into()),
            extra_env: vec![],
        });
        let id = "4a93475d-c4de-4515-a8b5-36e1fc439e27";
        let log = a.transcript_path(id);
        assert_eq!(
            log,
            Path::new("/g/antigravity-cli/brain")
                .join(id)
                .join(".system_generated/logs/transcript_full.jsonl")
        );
        assert_eq!(a.session_of_path(&log).as_deref(), Some(id));
        assert_eq!(
            a.session_of_path(Path::new("/g/antigravity-cli/brain/x/notes.md")),
            None
        );
        assert_eq!(a.acp_args(), ["acp", "--gemini-dir", "/g"]);
    }
}
