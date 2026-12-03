//! Claude Code adapter: drives the unmodified `claude` binary in print mode
//! with stream-json on stdin/stdout (SPEC §5.2), and reads its session store
//! `~/.claude/projects/<cwd-slug>/<session-id>.jsonl` (SPEC §5.5).
//!
//! Never reads, copies or proxies the user's OAuth token: we only run the
//! binary with the user's own login (SPEC §5.2, §12 policy).

pub mod clean;
mod fxhash;
pub mod incremental;
pub mod plan;
pub mod process;
mod record;
pub mod stream;
mod summary;
pub mod tasks;
pub mod transcript;
mod uuids;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;

use crate::{AgentAdapter, BackendStatus, Launch, LiveSession, RunOpts, SessionSummary};
pub use summary::{CachedSummary, SUMMARY_FORMAT, SummaryChanges};
use transcript::ParsedSession;

/// Oldest `claude` we accept. 2.1.x has `--fork-session` with
/// `--session-id`, `--resume-session-at` and stream-json control requests.
pub const MIN_VERSION: (u32, u32, u32) = (2, 1, 0);

/// Documented flags we rely on; checked against `claude --help`.
/// (`--resume-session-at` and `--permission-prompt-tool` are undocumented and
/// absent from `--help`; they are exercised by the M0 smoke test instead.)
pub const REQUIRED_FLAGS: &[&str] = &[
    "--input-format",
    "--output-format",
    "--include-partial-messages",
    "--fork-session",
    "--resume",
    "--session-id",
    "--permission-mode",
    "--mcp-config",
    "--settings",
    "--add-dir",
];

/// Inherited variables that would make the child think it is nested inside
/// another Claude Code session (e.g. when burrowd is started from one).
const SCRUB_ENV: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_PID",
];

/// Turns on Claude Code's to-do tools (`TaskCreate`, `TaskUpdate`, ...).
const TODO_TOOLS_ENV: &str = "CLAUDE_CODE_ENABLE_TODO_TOOLS";

#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    /// `claude` binary (`BURROW_CLAUDE_BIN`, default `claude` on PATH).
    pub bin: PathBuf,
    /// Overrides `$CLAUDE_CONFIG_DIR` / `~/.claude` for the store *and* is
    /// passed to the child as `CLAUDE_CONFIG_DIR` (tests point it at a temp dir).
    pub config_dir: Option<PathBuf>,
    /// Value for `CLAUDE_CODE_ENTRYPOINT`, if any (SPEC §5.2: verify which
    /// value makes sessions show in `claude --resume`).
    pub entrypoint: Option<String>,
    /// Extra environment for the child (tests: fake-claude knobs).
    pub extra_env: Vec<(String, String)>,
    /// Start the child with an empty environment (plus PATH, HOME and
    /// `extra_env`). Used by the mock-API smoke test to keep any ambient
    /// credentials away from the child.
    pub env_clear: bool,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            bin: std::env::var_os("BURROW_CLAUDE_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(|| "claude".into()),
            config_dir: None,
            entrypoint: std::env::var("BURROW_CLAUDE_ENTRYPOINT")
                .ok()
                .filter(|s| !s.is_empty()),
            extra_env: Vec::new(),
            env_clear: false,
        }
    }
}

/// Shown when `claude` isn't signed in (or its login expired).
pub const SIGN_IN_PROBLEM: &str = "The Claude CLI isn't signed in, so Burrow can't run turns. Run `claude auth login` in a terminal (or start `claude` and type /login), then send your message again.";

pub struct ClaudeAdapter {
    pub cfg: ClaudeConfig,
    /// Session list summaries, cached per file.
    summaries: summary::Summaries,
    /// Parses session files incrementally (they only grow).
    reader: std::sync::Arc<incremental::IncrementalReader>,
}

/// `/home/u/my.proj` → `-home-u-my-proj` (Claude Code's project dir name).
pub fn cwd_slug(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let tok = s
        .split_whitespace()
        .find(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut it = tok
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u32>());
    Some((
        it.next()?.ok()?,
        it.next()?.ok()?,
        it.next().and_then(|r| r.ok()).unwrap_or(0),
    ))
}

impl ClaudeAdapter {
    pub fn new(mut cfg: ClaudeConfig) -> Self {
        // Children run in the thread's cwd: a relative binary path must be
        // resolved now. (A bare name like `claude` is looked up on PATH.)
        if cfg.bin.components().count() > 1
            && let Ok(abs) = std::fs::canonicalize(&cfg.bin)
        {
            cfg.bin = abs;
        }
        // So is a relative config dir (`CLAUDE_CONFIG_DIR=claude`): children
        // get it absolute, or they would write their sessions under their
        // own cwd, where Burrow never looks. One from the environment is
        // passed on explicitly then; an absolute one is inherited as is.
        let relative_env = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .filter(|d| d.is_relative() && !d.as_os_str().is_empty());
        if let Some(d) = cfg.config_dir.take().or(relative_env) {
            cfg.config_dir = Some(std::path::absolute(&d).unwrap_or(d));
        }
        Self {
            cfg,
            summaries: Default::default(),
            reader: Default::default(),
        }
    }

    pub fn config_dir(&self) -> PathBuf {
        if let Some(d) = &self.cfg.config_dir {
            return d.clone();
        }
        if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR") {
            return PathBuf::from(d);
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".claude")
    }

    pub fn projects_dir(&self) -> PathBuf {
        self.config_dir().join("projects")
    }

    /// Where a session of `cwd` is written.
    pub fn session_path(&self, cwd: &Path, session_id: &str) -> PathBuf {
        self.projects_dir()
            .join(cwd_slug(&cwd.to_string_lossy()))
            .join(format!("{session_id}.jsonl"))
    }

    fn is_valid_session_id(id: &str) -> bool {
        (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }

    fn base_command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.cfg.bin);
        if self.cfg.env_clear {
            cmd.env_clear();
            for k in ["PATH", "HOME", "TERM"] {
                if let Some(v) = std::env::var_os(k) {
                    cmd.env(k, v);
                }
            }
        }
        for k in SCRUB_ENV {
            cmd.env_remove(k);
        }
        if let Some(d) = &self.cfg.config_dir {
            cmd.env("CLAUDE_CONFIG_DIR", d);
        }
        if let Some(e) = &self.cfg.entrypoint {
            cmd.env("CLAUDE_CODE_ENTRYPOINT", e);
        }
        // Claude Code 2.1.353 offers no to-do tool unless asked; with it,
        // it keeps a task list the plan panel shows (`plan.rs`). One set
        // in the daemon's environment or `extra_env` wins.
        if std::env::var_os(TODO_TOOLS_ENV).is_none() || self.cfg.env_clear {
            cmd.env(TODO_TOOLS_ENV, "1");
        }
        for (k, v) in &self.cfg.extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    /// The full argument list for a launch (exposed for tests and logging).
    pub fn args(&self, launch: &Launch, opts: &RunOpts) -> Vec<String> {
        let mut a: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if let Some(m) = &opts.model {
            a.extend(["--model".into(), m.clone()]);
        }
        if let Some(e) = &opts.effort {
            a.extend(["--effort".into(), e.clone()]);
        }
        if let Some(pm) = &opts.permission_mode {
            a.extend(["--permission-mode".into(), pm.clone()]);
        }
        // Ultracode is a session-scoped settings key, not a flag of its own.
        // Passed either way: off must win over an `ultracode: true` in the
        // user's or project's settings, as it does when switched live.
        a.extend([
            "--settings".into(),
            serde_json::json!({ "ultracode": opts.ultracode }).to_string(),
        ]);
        for d in &opts.add_dirs {
            a.extend(["--add-dir".into(), d.to_string_lossy().into_owned()]);
        }
        // Route permission prompts to us over stdio, also in modes that
        // don't ask (auto): the mode can change live to one that does, and
        // without the prompt tool `claude` would deny those requests itself.
        a.extend(["--permission-prompt-tool".into(), "stdio".into()]);
        match launch {
            Launch::New => {
                if let Some(id) = &opts.session_id {
                    a.extend(["--session-id".into(), id.clone()]);
                }
            }
            Launch::Resume { session_id } => a.extend(["--resume".into(), session_id.clone()]),
            Launch::Fork {
                parent_session_id,
                at_uuid,
            } => {
                a.extend([
                    "--resume".into(),
                    parent_session_id.clone(),
                    "--fork-session".into(),
                    "--resume-session-at".into(),
                    at_uuid.clone(),
                ]);
                if let Some(id) = &opts.session_id {
                    a.extend(["--session-id".into(), id.clone()]);
                }
            }
        }
        for c in &opts.mcp_configs {
            a.extend(["--mcp-config".into(), c.to_string_lossy().into_owned()]);
        }
        if opts.no_persist {
            a.push("--no-session-persistence".into());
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

    /// Every session in the projects dir, newest first (blocking: it reads
    /// files that changed since the last scan, only their new lines when
    /// they grew, and on up to 4 threads when there is a lot to read).
    /// Subagent transcripts (`<session>/subagents/*.jsonl`) are not sessions.
    pub fn scan_sessions(&self) -> Vec<SessionSummary> {
        let projects = self.projects_dir();
        let mut files = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&projects) {
            for dir in rd.flatten() {
                if !dir.path().is_dir() {
                    continue;
                }
                if let Ok(rd2) = std::fs::read_dir(dir.path()) {
                    for f in rd2.flatten() {
                        let p = f.path();
                        let valid = p
                            .file_stem()
                            .is_some_and(|s| Self::is_valid_session_id(&s.to_string_lossy()));
                        if valid && p.extension().is_some_and(|e| e == "jsonl") && p.is_file() {
                            files.push(p);
                        }
                    }
                }
            }
        }
        let mut out = self.summaries.scan(&files);
        out.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        out
    }

    /// Preloads session summaries that an earlier run stored (from
    /// [`Self::take_summary_changes`]), so a restart doesn't read every
    /// session again. Call it before the first scan. An entry is used only
    /// while its file still has the same inode, size and mtime, the rule
    /// the in-memory cache uses too; otherwise the session is summarized
    /// again (and reported as changed). The device number is not compared,
    /// since it can change across a reboot (btrfs subvolumes, NFS, ZFS).
    /// Only seed entries stored under the current [`SUMMARY_FORMAT`].
    pub fn seed_summaries(&self, cached: impl IntoIterator<Item = CachedSummary>) {
        self.summaries.seed(cached);
    }

    /// The summaries made, and the session files found gone, by scans since
    /// the last call. A daemon that persists summaries calls this after each
    /// scan, stores `changed` and deletes `removed`. Seeded entries that
    /// were still valid are not reported.
    ///
    /// Changes are recorded only from the first call of this or
    /// [`Self::seed_summaries`] on, so they don't pile up in an adapter
    /// whose changes nobody takes. Without a seed, the first call reports
    /// every summary made so far.
    pub fn take_summary_changes(&self) -> SummaryChanges {
        self.summaries.take_changes()
    }
}

/// The model for one-off questions: naming and filing conversations.
pub const TITLE_MODEL: &str = "haiku";

/// `claude -p` for a one-off question (the prompt on stdin): the small
/// model, no tools, no MCP servers, no settings, no session kept.
pub fn ask_args(instructions: &str) -> Vec<String> {
    [
        "-p",
        "--model",
        TITLE_MODEL,
        "--no-session-persistence",
        "--tools",
        "",
        "--strict-mcp-config",
        "--setting-sources",
        "",
        "--output-format",
        "text",
        "--system-prompt",
        instructions,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[async_trait]
impl AgentAdapter for ClaudeAdapter {
    fn backend(&self) -> &'static str {
        "claude"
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
                let v = parse_version(&out);
                st.version = Some(out.trim().to_string());
                st.version_ok = v.is_some_and(|v| v >= MIN_VERSION);
                if !st.version_ok {
                    st.problems.push(format!(
                        "claude {} is too old; Burrow needs >= {}.{}.{}",
                        out.trim(),
                        MIN_VERSION.0,
                        MIN_VERSION.1,
                        MIN_VERSION.2
                    ));
                }
            }
            _ => {
                // Not installed (or not runnable): its help and sign-in
                // can't say more, and every flag would read as missing.
                st.problems.push(format!(
                    "could not run `{} --version`; install Claude Code or set BURROW_CLAUDE_BIN",
                    self.cfg.bin.display()
                ));
                return st;
            }
        }
        if let Some((_, help)) = self.run_capture(&["--help"]).await {
            st.missing_flags = REQUIRED_FLAGS
                .iter()
                .filter(|f| !help.contains(*f))
                .map(|f| f.to_string())
                .collect();
            if !st.missing_flags.is_empty() {
                st.problems.push(format!(
                    "claude is missing flags: {}",
                    st.missing_flags.join(", ")
                ));
            }
        }
        if let Some((ok, _)) = self.run_capture(&["auth", "status"]).await {
            st.logged_in = Some(ok);
            if !ok {
                st.problems.push(SIGN_IN_PROBLEM.into());
            }
        }
        st
    }

    async fn list_sessions(&self) -> anyhow::Result<Vec<SessionSummary>> {
        Ok(self.scan_sessions())
    }

    async fn ask(&self, instructions: &str, prompt: &str) -> anyhow::Result<String> {
        let mut cmd = self.base_command();
        // Away from any project, so no CLAUDE.md comes along.
        cmd.args(ask_args(instructions))
            .current_dir(std::env::temp_dir());
        crate::title::run(cmd, prompt).await
    }

    fn locate(&self, session_id: &str, cwd_hint: Option<&Path>) -> Option<PathBuf> {
        if !Self::is_valid_session_id(session_id) {
            return None;
        }
        if let Some(cwd) = cwd_hint {
            let p = self.session_path(cwd, session_id);
            if p.is_file() {
                return Some(p);
            }
        }
        // The slug is lossy (and long paths get hashed): scan.
        let name = format!("{session_id}.jsonl");
        std::fs::read_dir(self.projects_dir())
            .ok()?
            .flatten()
            .map(|d| d.path().join(&name))
            .find(|p| p.is_file())
    }

    async fn read_session(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
    ) -> anyhow::Result<ParsedSession> {
        let path = self.locate(session_id, cwd_hint).ok_or_else(|| {
            anyhow::anyhow!(
                "session {session_id} not found in {}",
                self.projects_dir().display()
            )
        })?;
        let parsed = {
            let reader = self.reader.clone();
            tokio::task::spawn_blocking(move || reader.parse(&path)).await??
        };
        Ok(parsed)
    }

    async fn read_subagent(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
        agent_id: &str,
    ) -> anyhow::Result<Vec<burrow_protocol::Message>> {
        anyhow::ensure!(
            !agent_id.is_empty()
                && agent_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "not a subagent id: {agent_id}"
        );
        let session = self
            .locate(session_id, cwd_hint)
            .ok_or_else(|| anyhow::anyhow!("session {session_id} not found"))?;
        // `<project>/<session>.jsonl` → `<project>/<session>/subagents/`.
        let path = session
            .with_extension("")
            .join("subagents")
            .join(format!("agent-{agent_id}.jsonl"));
        tokio::task::spawn_blocking(move || {
            let raw = std::fs::read_to_string(&path).map_err(|e| {
                anyhow::anyhow!("no transcript for this subagent ({}): {e}", path.display())
            })?;
            Ok(transcript::ParsedSession::parse_subagent_str(&raw)
                .messages_after(None)
                .unwrap_or_default())
        })
        .await?
    }

    async fn record_images(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
        uuid: &str,
    ) -> anyhow::Result<Option<Vec<(String, String)>>> {
        let path = self
            .locate(session_id, cwd_hint)
            .ok_or_else(|| anyhow::anyhow!("session {session_id} not found"))?;
        let uuid = uuid.to_string();
        tokio::task::spawn_blocking(move || transcript::find_record_images(&path, &uuid)).await?
    }

    async fn launch(
        &self,
        cwd: &Path,
        launch: Launch,
        opts: RunOpts,
    ) -> anyhow::Result<LiveSession> {
        let args = self.args(&launch, &opts);
        let session_id = match &launch {
            Launch::Resume { session_id } => session_id.clone(),
            _ => opts.session_id.clone().unwrap_or_default(),
        };
        let mut cmd = self.base_command();
        cmd.args(&args).current_dir(cwd);
        tracing::debug!(bin = %self.cfg.bin.display(), ?args, cwd = %cwd.display(), "launching claude");
        process::spawn(cmd, session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_and_version() {
        assert_eq!(cwd_slug("/home/u/my.proj"), "-home-u-my-proj");
        assert_eq!(parse_version("2.1.333 (Claude Code)"), Some((2, 1, 333)));
        assert_eq!(parse_version("claude 1.0"), Some((1, 0, 0)));
        assert!(parse_version("2.1.333 (Claude Code)").unwrap() >= MIN_VERSION);
    }

    #[test]
    fn fork_args() {
        let a = ClaudeAdapter::new(ClaudeConfig::default());
        let args = a.args(
            &Launch::Fork {
                parent_session_id: "P".into(),
                at_uuid: "U".into(),
            },
            &RunOpts {
                permission_mode: Some("auto".into()),
                session_id: Some("NEW".into()),
                ..Default::default()
            },
        );
        let joined = args.join(" ");
        assert!(
            joined.contains("--resume P --fork-session --resume-session-at U --session-id NEW")
        );
        assert!(joined.contains("--permission-mode auto"));
        assert!(
            joined.contains("--permission-prompt-tool stdio"),
            "also in auto: the mode can change live to one that asks"
        );
        let args = a.args(&Launch::New, &RunOpts::default());
        assert!(args.join(" ").contains("--permission-prompt-tool stdio"));
        assert!(
            args.join(" ").contains(r#"--settings {"ultracode":false}"#),
            "ultracode off overrides the user's settings"
        );
        assert!(!args.contains(&"--add-dir".to_string()));
    }

    #[test]
    fn ultracode_and_add_dir_args() {
        let a = ClaudeAdapter::new(ClaudeConfig::default());
        let args = a.args(
            &Launch::New,
            &RunOpts {
                ultracode: true,
                add_dirs: vec!["/data/uploads".into(), "/other".into()],
                ..Default::default()
            },
        );
        let joined = args.join(" ");
        assert!(
            joined.contains(r#"--settings {"ultracode":true}"#),
            "{joined}"
        );
        assert!(
            joined.contains("--add-dir /data/uploads --add-dir /other"),
            "{joined}"
        );
    }
}
