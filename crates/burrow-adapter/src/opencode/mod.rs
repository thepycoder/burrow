//! OpenCode adapter: drives the unmodified `opencode` binary as an Agent
//! Client Protocol server (`opencode acp`, [`acp`]) and reads the sessions
//! it keeps in its SQLite database ([`transcript`]).
//!
//! What maps how (see also `docs/OPENCODE.md`):
//! * New session: `session/new`; the id comes back from OpenCode and
//!   reaches the daemon as [`crate::AgentEvent::SessionIdAssigned`].
//! * Resume: `session/load` (its replay of the history is skipped).
//! * Branch: `session/fork` copies the whole session, so a branch can
//!   start in its last turn only.
//! * Model: the `model` config option, `provider/model`. OpenCode lists its
//!   models itself (hundreds, across the providers it is set up for), so
//!   the adapter keeps the latest list ([`OpencodeAdapter::models`]).
//! * Permission mode: the primary agent (`build`, `plan`), the `mode`
//!   config option, or as OpenCode's config has it (`inherit`).
//!
//! Like the other adapters, this never reads or proxies the user's
//! provider keys: it only runs the binary with the user's own setup.

pub mod acp;
pub mod tools;
pub mod transcript;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use burrow_protocol::AgentModel;
use serde_json::Value;
use tokio::sync::watch;

use crate::claude::transcript::{ParsedSession, RecKind};
use crate::{AgentAdapter, BackendStatus, Launch, LiveSession, RunOpts, SessionSummary};

/// The backend name in Burrow's threads and protocol.
pub const BACKEND: &str = "opencode";

/// Oldest `opencode` this works with: sessions in `session_v2` (2.0).
/// Tested on 2.5.1.
pub const MIN_VERSION: (u32, u32, u32) = (2, 0, 0);

/// Shown when a turn fails for want of a sign-in.
pub const SIGN_IN_PROBLEM: &str = "OpenCode has no provider it can use for this model, so Burrow can't run OpenCode turns. Run `opencode auth login` in a terminal (or set the provider's API key where the daemon can see it), then send your message again.";

/// The folder (under the temp dir) where Burrow asks OpenCode for its
/// models; sessions there are Burrow's own and never listed.
const PROBE_DIR: &str = "burrow-opencode-probe";

#[derive(Debug, Clone)]
pub struct OpencodeConfig {
    /// `opencode` binary (`BURROW_OPENCODE_BIN`, else `opencode` on PATH,
    /// else `~/.opencode/bin/opencode`, where its installer puts it).
    pub bin: PathBuf,
    /// OpenCode's data folder (holding `opencode.db`); default
    /// `$XDG_DATA_HOME/opencode` or `~/.local/share/opencode`.
    pub data_dir: Option<PathBuf>,
    /// Extra environment for the child.
    pub extra_env: Vec<(String, String)>,
}

impl Default for OpencodeConfig {
    fn default() -> Self {
        Self {
            bin: std::env::var_os("BURROW_OPENCODE_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(default_bin),
            data_dir: None,
            extra_env: Vec::new(),
        }
    }
}

fn default_bin() -> PathBuf {
    if let Some(path) = std::env::var_os("PATH")
        && let Some(p) = std::env::split_paths(&path)
            .map(|d| d.join("opencode"))
            .find(|p| p.is_file())
    {
        return p;
    }
    if let Some(h) = dirs::home_dir() {
        for p in [
            h.join(".opencode").join("bin").join("opencode"),
            h.join(".local").join("bin").join("opencode"),
        ] {
            if p.is_file() {
                return p;
            }
        }
    }
    PathBuf::from("opencode")
}

/// "opencode v2.5.1" or "2.5.1" → (2, 5, 1).
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    s.split(|c: char| c.is_whitespace() || c == 'v')
        .find_map(|w| crate::claude::parse_version(w.trim_end_matches(['.', ','])))
}

#[derive(Clone)]
pub struct OpencodeAdapter {
    pub cfg: OpencodeConfig,
    /// The models OpenCode lists, latest first known.
    models: watch::Sender<Vec<AgentModel>>,
    /// Throwaway sessions (bring-back's summary, the model probe) still
    /// running: deleted when their process exits, and never listed.
    throwaway: Arc<Mutex<HashSet<String>>>,
}

impl OpencodeAdapter {
    pub fn new(mut cfg: OpencodeConfig) -> Self {
        if cfg.bin.components().count() > 1
            && let Ok(abs) = std::fs::canonicalize(&cfg.bin)
        {
            cfg.bin = abs;
        }
        Self {
            cfg,
            models: watch::channel(Vec::new()).0,
            throwaway: Default::default(),
        }
    }

    /// OpenCode's data folder.
    pub fn data_dir(&self) -> PathBuf {
        if let Some(d) = &self.cfg.data_dir {
            return d.clone();
        }
        std::env::var_os("XDG_DATA_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("share")))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("opencode")
    }

    /// The database holding its sessions.
    pub fn db_path(&self) -> PathBuf {
        self.data_dir().join("opencode.db")
    }

    /// Whether a changed path is the database (or its write-ahead log):
    /// what the daemon's watcher reacts to. Burrow only reads it, which
    /// touches `-shm` alone.
    pub fn is_db_path(&self, path: &Path) -> bool {
        path.parent() == Some(self.data_dir().as_path())
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "opencode.db" || n == "opencode.db-wal")
    }

    fn is_valid_id(id: &str) -> bool {
        (8..=64).contains(&id.len())
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    fn probe_dir() -> PathBuf {
        std::env::temp_dir().join(PROBE_DIR)
    }

    /// The models OpenCode offers, as last listed (empty until one of its
    /// sessions or [`Self::probe_models`] has listed them). Changes come
    /// to every receiver.
    pub fn models(&self) -> watch::Receiver<Vec<AgentModel>> {
        self.models.subscribe()
    }

    /// Takes in a model list. A session's plain list (no levels, no
    /// default: OpenCode names those only for the model it runs on) keeps
    /// what the probe found per model; the probe's own list replaces all.
    fn set_models(models: &watch::Sender<Vec<AgentModel>>, mut list: Vec<AgentModel>) {
        models.send_if_modified(|cur| {
            if !list.iter().any(|m| m.default || !m.efforts.is_empty()) {
                let probed: HashMap<&str, &AgentModel> =
                    cur.iter().map(|m| (m.id.as_str(), m)).collect();
                for m in &mut list {
                    if let Some(p) = probed.get(m.id.as_str()) {
                        m.efforts = p.efforts.clone();
                        m.default = p.default;
                    }
                }
            }
            if *cur == list {
                return false;
            }
            *cur = list;
            true
        });
    }

    /// Asks OpenCode for its models: a session opened in a scratch folder
    /// and deleted again (OpenCode lists them per session, with names).
    pub async fn probe_models(&self) -> anyhow::Result<usize> {
        let dir = Self::probe_dir();
        std::fs::create_dir_all(&dir)?;
        let opts = RunOpts {
            no_persist: true,
            ..Default::default()
        };
        let live = self.launch(&dir, Launch::New, opts).await?;
        live.control.shutdown();
        Ok(self.models.borrow().len())
    }

    /// The model for one-off questions (naming and filing threads): a small
    /// one OpenCode lists, else its default.
    pub fn title_model(&self) -> Option<String> {
        const SMALL: &[&str] = &[
            "haiku",
            "flash-lite",
            "flash",
            "mini",
            "nano",
            "luna",
            "small",
        ];
        let models = self.models.borrow();
        SMALL.iter().find_map(|s| {
            models
                .iter()
                .find(|m| {
                    let id = m.id.to_ascii_lowercase();
                    id.contains(s) && !id.contains("preview") && !id.ends_with("-free")
                })
                .map(|m| m.id.clone())
        })
    }

    fn base_command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.cfg.bin);
        for (k, v) in &self.cfg.extra_env {
            cmd.env(k, v);
        }
        if let Some(d) = &self.cfg.data_dir {
            // OpenCode follows XDG for its data folder.
            if let Some(parent) = d.parent() {
                cmd.env("XDG_DATA_HOME", parent);
            }
        }
        cmd
    }

    async fn run_capture(&self, args: &[&str]) -> Option<(bool, String)> {
        let mut cmd = self.base_command();
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .current_dir(std::env::temp_dir())
            .kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
            .await
            .ok()?
            .ok()?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Some((out.status.success(), text))
    }

    /// Every session with a prompt that isn't Burrow's own, newest first
    /// (blocking).
    pub fn scan_sessions(&self) -> anyhow::Result<Vec<SessionSummary>> {
        let db = self.db_path();
        if !db.is_file() {
            return Ok(Vec::new());
        }
        let c = transcript::open(&db)?;
        let rows = transcript::list(&c)?;
        let probe = Self::probe_dir().to_string_lossy().into_owned();
        let throwaway = self.throwaway.lock().unwrap().clone();
        let mut out = Vec::new();
        for r in rows {
            if r.prompts == 0 || r.directory == probe || throwaway.contains(&r.id) {
                continue;
            }
            // OpenCode names a session "New session - <time>" until it
            // titles it: the first prompt says more.
            let named = r.title.clone().filter(|t| !t.starts_with("New session - "));
            let title = match named {
                Some(t) => t,
                None => first_prompt(&c, &r.id).unwrap_or_else(|| "Untitled".into()),
            };
            // A one-off question of ours, about to be deleted.
            if crate::title::is_own(&title) {
                continue;
            }
            out.push(SessionSummary {
                session_id: r.id,
                cwd: r.directory,
                title,
                updated_at: r.time_updated,
                message_count: r.prompts,
                path: db.clone(),
            });
        }
        Ok(out)
    }

    /// Sessions changed after `since` (Unix ms), with their change time
    /// (blocking).
    pub fn changed_since(&self, since: i64) -> anyhow::Result<Vec<(String, i64)>> {
        let c = transcript::open(&self.db_path())?;
        transcript::changed_since(&c, since)
    }

    /// Deletes a session Burrow made for itself (blocking).
    fn delete_session(bin: &Path, env: &[(String, String)], id: &str) {
        if !Self::is_valid_id(id) {
            return;
        }
        let out = std::process::Command::new(bin)
            .args(["session", "delete", "--standalone", id])
            .envs(env.iter().map(|(k, v)| (k, v)))
            .current_dir(std::env::temp_dir())
            .stdin(std::process::Stdio::null())
            .output();
        if !out.as_ref().is_ok_and(|o| o.status.success()) {
            tracing::debug!("opencode: could not delete session {id}: {out:?}");
        }
    }

    async fn forget(&self, id: String) {
        let (bin, env) = (self.cfg.bin.clone(), self.cfg.extra_env.clone());
        let _ = tokio::task::spawn_blocking(move || Self::delete_session(&bin, &env, &id)).await;
    }
}

/// The text of a session's first prompt, as a title.
fn first_prompt(c: &rusqlite::Connection, id: &str) -> Option<String> {
    let data: String = c
        .query_row(
            "SELECT data FROM session_message WHERE session_id = ?1 AND type = 'user' ORDER BY seq LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .ok()?;
    let v: Value = serde_json::from_str(&data).ok()?;
    let t = v.get("text")?.as_str()?.trim();
    (!t.is_empty()).then(|| transcript::prompt_title(t))
}

/// `opencode run` for a one-off question: its own private server, an
/// archived session (deleted afterwards), JSON events.
pub fn ask_args(prompt: &str, model: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "run".into(),
        "--standalone".into(),
        "--archived".into(),
        "--format".into(),
        "json".into(),
    ];
    if let Some(m) = model {
        a.extend(["--model".into(), m.into()]);
    }
    a.push(prompt.into());
    a
}

/// The reply and the session id of an `opencode run --format json` run:
/// one JSON event per line, the reply in its `text` events.
pub fn parse_run(out: &str) -> anyhow::Result<(String, Option<String>)> {
    let mut reply = String::new();
    let mut id = None;
    let mut error = None;
    for l in out.lines() {
        let Ok(v) = serde_json::from_str::<Value>(l.trim()) else {
            continue;
        };
        if id.is_none() {
            id = v
                .get("sessionID")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        match v.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = v.pointer("/part/text").and_then(Value::as_str) {
                    reply.push_str(t);
                }
            }
            Some("error") => {
                error = Some(
                    v.pointer("/error/message")
                        .or_else(|| v.pointer("/error/data/message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string()),
                );
            }
            _ => {}
        }
    }
    match error {
        Some(e) if reply.trim().is_empty() => anyhow::bail!("opencode run failed: {e}"),
        _ if reply.trim().is_empty() && id.is_none() => {
            anyhow::bail!("opencode run printed no reply")
        }
        _ => Ok((reply, id)),
    }
}

/// A thread's permission mode as OpenCode's primary agent; `None` leaves
/// it as OpenCode's config or the session have it. Claude Code's `plan`,
/// which a thread may carry, is OpenCode's too.
pub fn session_mode(value: Option<&str>) -> Option<&'static str> {
    match value.unwrap_or("") {
        "build" => Some("build"),
        "plan" => Some("plan"),
        _ => None,
    }
}

/// Whether a branch at `at` can be made with `session/fork`, which copies
/// the whole session: `at` must be in its last turn.
pub fn forkable_at(parsed: &ParsedSession, at: &str) -> Result<(), String> {
    let i = parsed
        .chain
        .iter()
        .position(|r| r.uuid == at)
        .ok_or_else(|| format!("message {at} is not in this session"))?;
    if parsed.chain[i + 1..]
        .iter()
        .any(|r| r.kind == RecKind::UserPrompt)
    {
        return Err(
            "OpenCode can only branch from its session's last turn: it forks whole sessions".into(),
        );
    }
    Ok(())
}

#[async_trait]
impl AgentAdapter for OpencodeAdapter {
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
                        "opencode {first} is too old; Burrow needs >= {}.{}.{} (run `opencode upgrade`)",
                        MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
                    ));
                }
            }
            _ => st.problems.push(format!(
                "could not run `{} --version`; install OpenCode (curl -fsSL https://opencode.ai/install | bash) or set BURROW_OPENCODE_BIN",
                self.cfg.bin.display()
            )),
        }
        if st.version.is_some()
            && let Some((ok, _)) = self.run_capture(&["acp", "--help"]).await
            && !ok
        {
            st.missing_flags.push("acp".into());
            st.problems
                .push("this opencode has no `acp` (Agent Client Protocol) command".into());
        }
        st
    }

    /// `opencode run` on a small model it lists (on its default model when
    /// there is none, or that one fails). The run's session is deleted.
    async fn ask(&self, _instructions: &str, prompt: &str) -> anyhow::Result<String> {
        let run = |model: Option<String>| {
            let mut cmd = self.base_command();
            cmd.args(ask_args(prompt, model.as_deref()))
                .current_dir(std::env::temp_dir());
            async move {
                let out = crate::title::run(cmd, "").await?;
                let parsed = parse_run(&out);
                // Delete what the run made, failed or not.
                let id = match &parsed {
                    Ok((_, id)) => id.clone(),
                    Err(_) => out.lines().find_map(|l| {
                        serde_json::from_str::<Value>(l)
                            .ok()?
                            .get("sessionID")?
                            .as_str()
                            .map(str::to_string)
                    }),
                };
                if let Some(id) = id {
                    self.forget(id).await;
                }
                parsed.map(|(reply, _)| reply)
            }
        };
        let small = self.title_model();
        if small.is_some() {
            match run(small.clone()).await {
                Ok(t) => return Ok(t),
                Err(e) => {
                    tracing::debug!("opencode title on {small:?}: {e:#}; trying its default model")
                }
            }
        }
        run(None).await
    }

    async fn list_sessions(&self) -> anyhow::Result<Vec<SessionSummary>> {
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.scan_sessions()).await?
    }

    fn locate(&self, session_id: &str, _cwd_hint: Option<&Path>) -> Option<PathBuf> {
        if !Self::is_valid_id(session_id) {
            return None;
        }
        let p = self.db_path();
        p.is_file().then_some(p)
    }

    async fn read_session(
        &self,
        session_id: &str,
        _cwd_hint: Option<&Path>,
    ) -> anyhow::Result<ParsedSession> {
        if !Self::is_valid_id(session_id) {
            anyhow::bail!("not an OpenCode session id: {session_id}");
        }
        let db = self.db_path();
        let id = session_id.to_string();
        let read = tokio::task::spawn_blocking(move || transcript::read(&db, &id)).await??;
        match read {
            Some((_, parsed)) => Ok(parsed),
            None => anyhow::bail!(
                "OpenCode session {session_id} not found in {}",
                self.db_path().display()
            ),
        }
    }

    /// A subagent's trace is its child session (`agent_id`), which the
    /// listing leaves out.
    async fn read_subagent(
        &self,
        _session_id: &str,
        _cwd_hint: Option<&Path>,
        agent_id: &str,
    ) -> anyhow::Result<Vec<burrow_protocol::Message>> {
        if !Self::is_valid_id(agent_id) {
            anyhow::bail!("not an OpenCode session id: {agent_id}");
        }
        let db = self.db_path();
        let id = agent_id.to_string();
        let read = tokio::task::spawn_blocking(move || transcript::read(&db, &id)).await??;
        match read {
            Some((row, parsed)) if row.parent_id.is_some() => {
                Ok(parsed.messages_after(None).unwrap_or_default())
            }
            Some(_) => anyhow::bail!("OpenCode session {agent_id} is not a subagent's"),
            None => anyhow::bail!("OpenCode session {agent_id} not found"),
        }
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
                let parsed = self.read_session(parent_session_id, Some(cwd)).await?;
                forkable_at(&parsed, at_uuid).map_err(|e| anyhow::anyhow!(e))?;
                acp::Open::Fork(parent_session_id.clone())
            }
        };
        let on_exit: Option<Box<dyn FnOnce(String) + Send>> = if opts.no_persist {
            let bin = self.cfg.bin.clone();
            let env = self.cfg.extra_env.clone();
            let throwaway = self.throwaway.clone();
            Some(Box::new(move |id: String| {
                OpencodeAdapter::delete_session(&bin, &env, &id);
                throwaway.lock().unwrap().remove(&id);
            }))
        } else {
            None
        };
        let models = self.models.clone();
        let on_models: acp::OnModels =
            Arc::new(move |list: Vec<AgentModel>| Self::set_models(&models, list));
        let mut cmd = self.base_command();
        tracing::debug!(bin = %self.cfg.bin.display(), cwd = %cwd.display(), ?launch, "launching opencode acp");
        cmd.arg("acp");
        let plan = acp::LaunchPlan {
            cmd,
            cwd: cwd.to_path_buf(),
            open,
            mcp_servers: crate::antigravity::mcp_servers(&opts.mcp_configs),
            add_dirs: opts.add_dirs.clone(),
            options: acp::SessionOptions {
                model: opts.model.clone(),
                effort: opts.effort.clone(),
                mode: session_mode(opts.permission_mode.as_deref()).map(str::to_string),
                // Only Burrow's own probe runs in its scratch folder.
                probe_efforts: cwd == Self::probe_dir(),
            },
            on_exit,
            on_models: Some(on_models),
        };
        let live = acp::launch(plan).await?;
        if opts.no_persist {
            self.throwaway
                .lock()
                .unwrap()
                .insert(live.session_id.clone());
        }
        Ok(live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions() {
        assert_eq!(parse_version("opencode v2.5.1"), Some((2, 5, 1)));
        assert_eq!(parse_version("2.5.1"), Some((2, 5, 1)));
        assert!(parse_version("1.14.0").unwrap() < MIN_VERSION);
    }

    #[test]
    fn permission_modes_map_to_agents() {
        use burrow_protocol::backends;
        let modes: Vec<Option<&str>> = backends::permission_modes(backends::OPENCODE)
            .iter()
            .map(|(v, _)| session_mode(Some(v)))
            .collect();
        assert_eq!(modes, [None, Some("build"), Some("plan")]);
        assert_eq!(session_mode(Some("acceptEdits")), None);
    }

    #[test]
    fn run_results() {
        let out = concat!(
            r#"{"type":"step_start","sessionID":"ses_d79c714f3ffem7eu3V24RmpxBl","part":{"type":"step-start"}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_d79c714f3ffem7eu3V24RmpxBl","part":{"type":"text","text":"tiny title"}}"#,
            "\n",
            r#"{"type":"step_finish","sessionID":"ses_d79c714f3ffem7eu3V24RmpxBl","part":{"type":"step-finish","reason":"stop"}}"#,
        );
        assert_eq!(
            parse_run(out).unwrap(),
            (
                "tiny title".to_string(),
                Some("ses_d79c714f3ffem7eu3V24RmpxBl".to_string())
            )
        );
        assert!(
            parse_run(r#"{"type":"error","sessionID":"s","error":{"message":"quota"}}"#).is_err()
        );
        assert!(parse_run("not json").is_err());
        assert_eq!(
            ask_args("p", Some("x/y")),
            [
                "run",
                "--standalone",
                "--archived",
                "--format",
                "json",
                "--model",
                "x/y",
                "p"
            ]
        );
    }

    #[test]
    fn sessions_are_listed_from_the_database() {
        use transcript::tests::{add_message, add_session, fixture};
        let dir = tempfile::tempdir().unwrap();
        let a = OpencodeAdapter::new(OpencodeConfig {
            bin: "opencode".into(),
            data_dir: Some(dir.path().to_path_buf()),
            extra_env: vec![],
        });
        let c = fixture(&a.db_path());
        add_session(
            &c,
            "ses_aaaaaaaa1",
            "/p",
            Some("New session - 2026-12-17T22:53:11.411Z"),
            2_000,
        );
        add_message(
            &c,
            "ses_aaaaaaaa1",
            "m1",
            1,
            "user",
            json!({"text": "Fix the   build"}),
        );
        add_session(&c, "ses_aaaaaaaa2", "/q", Some("Named"), 3_000);
        add_message(&c, "ses_aaaaaaaa2", "m2", 1, "user", json!({"text": "x"}));
        // No prompt yet; and a probe of Burrow's own.
        add_session(&c, "ses_aaaaaaaa3", "/q", None, 4_000);
        let probe = OpencodeAdapter::probe_dir().to_string_lossy().into_owned();
        add_session(&c, "ses_aaaaaaaa4", &probe, None, 5_000);
        add_message(&c, "ses_aaaaaaaa4", "m4", 1, "user", json!({"text": "x"}));
        let got: Vec<(String, String, u32)> = a
            .scan_sessions()
            .unwrap()
            .into_iter()
            .map(|s| (s.session_id, s.title, s.message_count))
            .collect();
        assert_eq!(
            got,
            [
                ("ses_aaaaaaaa2".to_string(), "Named".to_string(), 1),
                ("ses_aaaaaaaa1".to_string(), "Fix the build".to_string(), 1),
            ]
        );
        assert!(a.is_db_path(&dir.path().join("opencode.db-wal")));
        assert!(!a.is_db_path(&dir.path().join("opencode.db-shm")));
        assert_eq!(a.locate("ses_aaaaaaaa2", None), Some(a.db_path()));
    }

    /// A session's plain model list keeps the levels and default the probe
    /// found; the probe's next list replaces them.
    #[test]
    fn probed_levels_survive_a_sessions_model_list() {
        let a = OpencodeAdapter::new(OpencodeConfig::default());
        let probed = |id: &str, efforts: &[&str], default: bool| AgentModel {
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            default,
            ..acp::agent_model(id, id)
        };
        OpencodeAdapter::set_models(
            &a.models,
            vec![
                probed("tx/deepseek", &["low", "high", "max"], true),
                probed("tx/glm", &[], false),
            ],
        );
        OpencodeAdapter::set_models(
            &a.models,
            vec![
                acp::agent_model("tx/deepseek", "tx/deepseek"),
                acp::agent_model("tx/glm", "tx/glm"),
                acp::agent_model("tx/new", "tx/new"),
            ],
        );
        let now = a.models().borrow().clone();
        assert_eq!(now[0].efforts, ["low", "high", "max"]);
        assert!(now[0].default);
        assert!(now[1].efforts.is_empty() && now[2].efforts.is_empty());
        OpencodeAdapter::set_models(
            &a.models,
            vec![
                probed("tx/deepseek", &[], false),
                probed("tx/glm", &["max"], true),
            ],
        );
        let now = a.models().borrow().clone();
        assert!(now[0].efforts.is_empty() && !now[0].default);
        assert_eq!(now[1].efforts, ["max"]);
    }

    #[test]
    fn a_small_model_names_threads() {
        let a = OpencodeAdapter::new(OpencodeConfig::default());
        assert_eq!(a.title_model(), None);
        OpencodeAdapter::set_models(
            &a.models,
            vec![
                acp::agent_model("openai/gpt-6-sol", "OpenAI / GPT-6 Sol"),
                acp::agent_model("anthropic/claude-haiku-5-5", "Anthropic / Claude Haiku 5.5"),
            ],
        );
        assert_eq!(
            a.title_model().as_deref(),
            Some("anthropic/claude-haiku-5-5")
        );
        assert_eq!(a.models().borrow().len(), 2);
    }
}
