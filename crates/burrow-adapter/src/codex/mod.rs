//! OpenAI Codex CLI adapter: drives the unmodified `codex` binary as an
//! app-server (`codex app-server`, [`app_server`]) and reads its session
//! store `<CODEX_HOME>/sessions/YYYY/MM/DD/rollout-*.jsonl` ([`rollout`]).
//!
//! What maps how (see also `docs/CODEX.md`):
//! * New session: `thread/start`; the id comes back from Codex and reaches
//!   the daemon as [`crate::AgentEvent::SessionIdAssigned`].
//! * Resume: `thread/resume`.
//! * Fork at a record: `thread/fork` through the record's turn
//!   (`lastTurnId`); bring-back's throwaway fork is `ephemeral` and writes
//!   nothing.
//! * Model and effort: `turn/start` overrides, so they change live from
//!   the next turn on.
//! * Edit in place: `thread/revert` to before the message's turn.
//! * A thread's permission mode is one of Codex's presets
//!   (`burrow_protocol::backends::permission_modes("codex")`): a sandbox
//!   and an approval policy, and for auto-review its reviewer model. See
//!   [`permissions`].
//!
//! Like the other adapters, this never reads or proxies the user's OpenAI
//! credentials: it only runs the binary with the user's own sign-in.

pub mod app_server;
pub mod directives;
pub mod rollout;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;

use crate::claude::incremental::IncrementalReader;
use crate::claude::transcript::ParsedSession;
use crate::{AgentAdapter, BackendStatus, Launch, LiveSession, RunOpts, SessionSummary};
use rollout::{RolloutLines, SessionMeta, parse_file_name};

/// The backend name in Burrow's threads and protocol.
pub const BACKEND: &str = "codex";

/// Oldest `codex` this was checked against (`thread/fork` with
/// `lastTurnId`, `thread/revert`, paginated rollouts).
pub const MIN_VERSION: (u32, u32, u32) = (0, 170, 0);

/// Shown when `codex` isn't signed in.
pub const SIGN_IN_PROBLEM: &str = "The Codex CLI isn't signed in, so Burrow can't run Codex turns. Run `codex login` in a terminal, then send your message again.";

/// How long a scan of the store's file names is reused.
const INDEX_TTL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct CodexConfig {
    /// `codex` binary (`BURROW_CODEX_BIN`, else `codex` on PATH).
    pub bin: PathBuf,
    /// Overrides `$CODEX_HOME` / `~/.codex` for the store, and is passed to
    /// the child as `CODEX_HOME`.
    pub home: Option<PathBuf>,
    /// Extra environment for the child.
    pub extra_env: Vec<(String, String)>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            bin: std::env::var_os("BURROW_CODEX_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(|| which("codex").unwrap_or_else(|| PathBuf::from("codex"))),
            home: None,
            extra_env: Vec::new(),
        }
    }
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// "codex-cli 0.172.0" → (0, 172, 0).
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    crate::claude::parse_version(s)
}

/// A file as it was when read (inode, size, mtime): a cached result is
/// valid while this is unchanged.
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

    fn at(path: &Path) -> Option<Self> {
        std::fs::metadata(path).ok().map(|m| Self::of(&m))
    }
}

/// One rollout file of the store.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RolloutFile {
    path: PathBuf,
    /// `2026-12-02T21-10-23`: generations sort by it.
    time: String,
    generation: Option<String>,
}

/// The store's rollout files by thread, and by the id a `history_base`
/// names them with.
#[derive(Debug, Default)]
struct Index {
    threads: HashMap<String, Vec<RolloutFile>>,
    by_rollout_id: HashMap<String, PathBuf>,
    scanned: Option<Instant>,
}

impl Index {
    /// The thread's current rollout: its newest generation.
    fn current(&self, thread: &str) -> Option<&RolloutFile> {
        self.threads.get(thread)?.iter().max_by(|a, b| {
            (&a.time, a.generation.is_some()).cmp(&(&b.time, b.generation.is_some()))
        })
    }
}

/// A session's list entry, cached with the state of its file.
struct CachedEntry {
    stamp: FileStamp,
    /// `None`: not a session to list (a subagent's, or no prompt yet).
    summary: Option<SessionSummary>,
}

/// A parsed prefix of a rollout (a `history_base`): fixed once written.
type BaseKey = (PathBuf, u64);

/// Reads Codex's session store (blocking); shared with blocking tasks.
pub struct Store {
    home: PathBuf,
    reader: IncrementalReader<RolloutLines>,
    index: Mutex<Index>,
    summaries: Mutex<HashMap<PathBuf, CachedEntry>>,
    bases: Mutex<HashMap<BaseKey, (Instant, Arc<ParsedSession>)>>,
    /// Compressed rollouts, read whole (they don't change).
    compressed: Mutex<HashMap<PathBuf, (FileStamp, Arc<ParsedSession>)>>,
    names: Mutex<Option<(FileStamp, HashMap<String, String>)>>,
}

pub struct CodexAdapter {
    pub cfg: CodexConfig,
    store: Arc<Store>,
}

impl CodexAdapter {
    pub fn new(mut cfg: CodexConfig) -> Self {
        if cfg.bin.components().count() > 1
            && let Ok(abs) = std::fs::canonicalize(&cfg.bin)
        {
            cfg.bin = abs;
        }
        let home = cfg.home.clone().unwrap_or_else(default_home);
        Self {
            cfg,
            store: Arc::new(Store {
                home,
                reader: Default::default(),
                index: Mutex::new(Index::default()),
                summaries: Mutex::new(HashMap::new()),
                bases: Mutex::new(HashMap::new()),
                compressed: Mutex::new(HashMap::new()),
                names: Mutex::new(None),
            }),
        }
    }

    /// The store, for blocking reads.
    pub fn store(&self) -> Arc<Store> {
        self.store.clone()
    }

    pub fn home(&self) -> PathBuf {
        self.store.home.clone()
    }

    /// `<home>/sessions`: `YYYY/MM/DD/rollout-*.jsonl`.
    pub fn sessions_dir(&self) -> PathBuf {
        self.store.sessions_dir()
    }

    /// `<home>/session_index.jsonl`: thread names.
    pub fn session_index_path(&self) -> PathBuf {
        self.store.session_index_path()
    }

    /// Every session to list, newest first (blocking; see
    /// [`Store::scan_sessions`]).
    pub fn scan_sessions(&self) -> Vec<SessionSummary> {
        self.store.scan_sessions()
    }

    /// The thread a changed path belongs to ([`Store::session_of_path`]).
    pub fn session_of_path(&self, path: &Path) -> Option<String> {
        self.store.session_of_path(path)
    }

    /// Asks Codex for the models it offers (`crate::models`).
    pub async fn probe_models(&self) -> anyhow::Result<Vec<burrow_protocol::AgentModel>> {
        crate::models::probe_codex(self.base_command()).await
    }

    fn base_command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.cfg.bin);
        if let Some(h) = &self.cfg.home {
            cmd.env("CODEX_HOME", h);
        }
        for (k, v) in &self.cfg.extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Arguments of `codex app-server` for a launch: the extra MCP servers
    /// (Claude Code's `{"mcpServers": …}` files) as `-c mcp_servers.<name>`
    /// overrides. The uploads folder needs nothing: Codex's sandboxes read
    /// the whole disk.
    pub fn args(&self, opts: &RunOpts) -> Vec<String> {
        let mut a = vec!["app-server".to_string()];
        for c in &opts.mcp_configs {
            let Ok(raw) = std::fs::read_to_string(c) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            for (name, server) in v
                .get("mcpServers")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                if let Some(table) = mcp_server_toml(server) {
                    a.extend([
                        "-c".into(),
                        format!("mcp_servers.{}={table}", toml_key(name)),
                    ]);
                }
            }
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

    /// Whether the CLI has a sign-in to use: an API key in the environment
    /// or its `auth.json`. `None` when that can't be told (a keyring).
    pub fn signed_in(&self) -> Option<bool> {
        let env = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        if ["OPENAI_API_KEY", "CODEX_API_KEY"].iter().any(|k| env(k)) {
            return Some(true);
        }
        let raw = match std::fs::read_to_string(self.store.home.join("auth.json")) {
            Ok(r) => r,
            Err(_) => {
                // A keyring may hold it (`cli_auth_credentials_store`).
                let cfg = std::fs::read_to_string(self.store.home.join("config.toml")).ok();
                return if cfg.is_some_and(|c| c.contains("cli_auth_credentials_store")) {
                    None
                } else {
                    Some(false)
                };
            }
        };
        let v: Value = serde_json::from_str(&raw).ok()?;
        let has = |k: &str| v.get(k).is_some_and(|x| !x.is_null() && x != "");
        Some(has("tokens") || has("OPENAI_API_KEY"))
    }
}

/// `$CODEX_HOME`, else `~/.codex`.
fn default_home() -> PathBuf {
    if let Some(d) = std::env::var_os("CODEX_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex")
}

impl Store {
    /// `<home>/sessions`: `YYYY/MM/DD/rollout-*.jsonl`.
    pub fn sessions_dir(&self) -> PathBuf {
        self.home.join("sessions")
    }

    /// `<home>/session_index.jsonl`: thread names.
    pub fn session_index_path(&self) -> PathBuf {
        self.home.join("session_index.jsonl")
    }

    /// Scans the store's file names (blocking), at most every
    /// [`INDEX_TTL`] unless `force`d.
    fn refresh_index(&self, force: bool) {
        {
            let idx = self.index.lock().unwrap();
            if !force && idx.scanned.is_some_and(|t| t.elapsed() < INDEX_TTL) {
                return;
            }
        }
        let mut threads: HashMap<String, Vec<RolloutFile>> = HashMap::new();
        let mut by_rollout_id = HashMap::new();
        let dir = self.sessions_dir();
        // YYYY/MM/DD.
        let subdirs = |d: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(d)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| e.path())
                        .collect()
                })
                .unwrap_or_default()
        };
        for y in subdirs(&dir) {
            for m in subdirs(&y) {
                for d in subdirs(&m) {
                    let Ok(rd) = std::fs::read_dir(&d) else {
                        continue;
                    };
                    for e in rd.flatten() {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let Some((time, thread, generation)) = parse_file_name(&name) else {
                            continue;
                        };
                        let path = e.path();
                        by_rollout_id
                            .insert(generation.unwrap_or(thread).to_string(), path.clone());
                        threads
                            .entry(thread.to_string())
                            .or_default()
                            .push(RolloutFile {
                                path,
                                time: time.to_string(),
                                generation: generation.map(str::to_string),
                            });
                    }
                }
            }
        }
        *self.index.lock().unwrap() = Index {
            threads,
            by_rollout_id,
            scanned: Some(Instant::now()),
        };
    }

    /// The current rollout of thread `id` (blocking).
    fn locate_current(&self, id: &str) -> Option<PathBuf> {
        if !is_valid_id(id) {
            return None;
        }
        self.refresh_index(false);
        let found = self
            .index
            .lock()
            .unwrap()
            .current(id)
            .map(|f| f.path.clone());
        match found {
            Some(p) if p.is_file() => Some(p),
            // A new session, or one moved since the scan.
            _ => {
                self.refresh_index(true);
                self.index
                    .lock()
                    .unwrap()
                    .current(id)
                    .map(|f| f.path.clone())
            }
        }
    }

    /// Thread names (`session_index.jsonl`), read again when it changed.
    fn names(&self) -> HashMap<String, String> {
        let path = self.session_index_path();
        let Some(stamp) = FileStamp::at(&path) else {
            return HashMap::new();
        };
        let mut cache = self.names.lock().unwrap();
        if let Some((s, names)) = cache.as_ref()
            && *s == stamp
        {
            return names.clone();
        }
        let names = std::fs::read_to_string(&path)
            .map(|r| rollout::parse_session_index(&r))
            .unwrap_or_default();
        *cache = Some((stamp, names.clone()));
        names
    }

    /// Parses one rollout file on its own (blocking): incrementally, or
    /// whole when compressed. Also returns its `session_meta`.
    fn parse_own(&self, path: &Path) -> std::io::Result<(ParsedSession, Option<SessionMeta>)> {
        if path.extension().is_some_and(|e| e == "zst") {
            let stamp = FileStamp::at(path).ok_or_else(|| std::io::Error::other("gone"))?;
            if let Some((s, p)) = self.compressed.lock().unwrap().get(path)
                && *s == stamp
            {
                let meta = SessionMeta::of_text(&first_line_zst(path)?);
                return Ok(((**p).clone(), meta));
            }
            let raw = read_zst(path)?;
            let (p, st) = rollout::parse_str(&raw);
            let meta = st.meta().cloned();
            let mut c = self.compressed.lock().unwrap();
            if c.len() > 16 {
                c.clear();
            }
            c.insert(path.to_path_buf(), (stamp, Arc::new(p.clone())));
            return Ok((p, meta));
        }
        let parsed = self.reader.parse(path)?;
        let meta = SessionMeta::of_text(&first_line(path)?);
        Ok((parsed, meta))
    }

    /// The parse of the first `len` bytes of rollout `id` (a
    /// `history_base`), with its own base joined on (blocking).
    fn parse_base(
        &self,
        rollout_id: &str,
        len: u64,
        depth: u32,
    ) -> std::io::Result<Arc<ParsedSession>> {
        if depth > 32 {
            return Err(std::io::Error::other("history_base chain too long"));
        }
        self.refresh_index(false);
        let mut path = self
            .index
            .lock()
            .unwrap()
            .by_rollout_id
            .get(rollout_id)
            .cloned();
        if path.is_none() {
            self.refresh_index(true);
            path = self
                .index
                .lock()
                .unwrap()
                .by_rollout_id
                .get(rollout_id)
                .cloned();
        }
        let path = path.ok_or_else(|| {
            std::io::Error::other(format!("Codex rollout {rollout_id} not found"))
        })?;
        let key = (path.clone(), len);
        if let Some((_, p)) = self.bases.lock().unwrap().get_mut(&key).map(|e| {
            e.0 = Instant::now();
            e.clone()
        }) {
            return Ok(p);
        }
        let raw = if path.extension().is_some_and(|e| e == "zst") {
            read_zst(&path)?
        } else {
            let bytes = std::fs::read(&path)?;
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let cut = (len as usize).min(raw.len());
        let prefix = raw.get(..cut).unwrap_or(&raw);
        let (own, st) = rollout::parse_str(prefix);
        let parsed = match st.meta().and_then(|m| m.history_base.clone()) {
            Some(b) => rollout::join(
                &*self.parse_base(&b.rollout_id, b.end_byte_offset, depth + 1)?,
                own,
            ),
            None => own,
        };
        let parsed = Arc::new(parsed);
        let mut bases = self.bases.lock().unwrap();
        if bases.len() >= 8
            && let Some(oldest) = bases
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
        {
            bases.remove(&oldest);
        }
        bases.insert(key, (Instant::now(), parsed.clone()));
        Ok(parsed)
    }

    /// A rollout's whole conversation: its base's records and its own
    /// (blocking).
    pub fn parse_path(&self, path: &Path) -> std::io::Result<(ParsedSession, Option<SessionMeta>)> {
        let (own, meta) = self.parse_own(path)?;
        let parsed = match meta.as_ref().and_then(|m| m.history_base.clone()) {
            Some(b) => rollout::join(&*self.parse_base(&b.rollout_id, b.end_byte_offset, 0)?, own),
            None => own,
        };
        Ok((parsed, meta))
    }

    /// The turn holding record `uuid` of thread `thread` (blocking): where a
    /// fork at that record cuts.
    pub fn turn_of(&self, thread: &str, uuid: &str) -> anyhow::Result<Option<String>> {
        let mut path = self
            .locate_current(thread)
            .ok_or_else(|| anyhow::anyhow!("Codex thread {thread} not found"))?;
        for _ in 0..32 {
            let raw = if path.extension().is_some_and(|e| e == "zst") {
                read_zst(&path)?
            } else {
                String::from_utf8_lossy(&std::fs::read(&path)?).into_owned()
            };
            let (_, st) = rollout::parse_str(&raw);
            if let Some(t) = st.turn_of(uuid) {
                return Ok(Some(t.to_string()));
            }
            // Further back, in the rollout this one continues.
            let Some(b) = st.meta().and_then(|m| m.history_base.clone()) else {
                break;
            };
            self.refresh_index(false);
            match self.index.lock().unwrap().by_rollout_id.get(&b.rollout_id) {
                Some(p) => path = p.clone(),
                None => break,
            }
        }
        // A legacy record's id names its turn.
        Ok(uuid
            .rsplit_once(rollout::PART_SEP)
            .map(|(t, _)| t.to_string())
            .filter(|t| !t.starts_with('l')))
    }

    /// Every session with its title, folder, last activity and prompt
    /// count, newest first (blocking: it reads the rollouts that changed
    /// since the last scan).
    pub fn scan_sessions(&self) -> Vec<SessionSummary> {
        self.refresh_index(true);
        let current: Vec<(String, PathBuf)> = {
            let idx = self.index.lock().unwrap();
            idx.threads
                .keys()
                .filter_map(|t| Some((t.clone(), idx.current(t)?.path.clone())))
                .collect()
        };
        let names = self.names();
        let mut cache = self.summaries.lock().unwrap();
        cache.retain(|p, _| current.iter().any(|(_, c)| c == p));
        let mut out = Vec::new();
        for (thread, path) in current {
            let Some(stamp) = FileStamp::at(&path) else {
                continue;
            };
            let entry = match cache.get(&path) {
                Some(c) if c.stamp == stamp => c.summary.clone(),
                _ => {
                    let summary = self.summarize(&thread, &path);
                    cache.insert(
                        path.clone(),
                        CachedEntry {
                            stamp,
                            summary: summary.clone(),
                        },
                    );
                    summary
                }
            };
            if let Some(mut s) = entry {
                if let Some(n) = names.get(&thread) {
                    s.title = rollout::prompt_title(n);
                }
                out.push(s);
            }
        }
        out.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        out
    }

    /// The list entry of one thread, or `None` when it isn't one to list.
    fn summarize(&self, thread: &str, path: &Path) -> Option<SessionSummary> {
        let (parsed, meta) = self.parse_path(path).ok()?;
        let meta = meta.unwrap_or_default();
        if meta.subagent {
            return None;
        }
        let count = parsed.prompt_count() as u32;
        if count == 0 {
            return None;
        }
        Some(SessionSummary {
            session_id: thread.to_string(),
            cwd: meta.cwd.or(parsed.cwd.clone()).unwrap_or_default(),
            title: parsed.title.clone().unwrap_or_else(|| "Untitled".into()),
            updated_at: parsed.updated_at,
            message_count: count,
            path: path.to_path_buf(),
        })
    }

    /// The thread a path under [`Self::sessions_dir`] belongs to, when a
    /// change there can change its transcript (a rollout file). A rollout
    /// the index doesn't have yet (a new thread, or a new generation after
    /// a revert) is added to it, so the next read finds it at once.
    pub fn session_of_path(&self, path: &Path) -> Option<String> {
        path.strip_prefix(self.sessions_dir()).ok()?;
        let name = path.file_name()?.to_string_lossy();
        let (time, thread, generation) = parse_file_name(&name)?;
        let mut idx = self.index.lock().unwrap();
        if idx.scanned.is_some() && path.is_file() {
            let files = idx.threads.entry(thread.to_string()).or_default();
            if !files.iter().any(|f| f.path == path) {
                files.push(RolloutFile {
                    path: path.to_path_buf(),
                    time: time.to_string(),
                    generation: generation.map(str::to_string),
                });
                idx.by_rollout_id
                    .insert(generation.unwrap_or(thread).to_string(), path.to_path_buf());
            }
        }
        Some(thread.to_string())
    }

    /// The images of record `uuid` (a prompt item) in thread `thread`.
    fn find_images(
        &self,
        thread: &str,
        uuid: &str,
    ) -> anyhow::Result<Option<Vec<(String, String)>>> {
        let path = self
            .locate_current(thread)
            .ok_or_else(|| anyhow::anyhow!("Codex thread {thread} not found"))?;
        let mut candidates = vec![path];
        // An item before a fork or revert is in the rollout it continues.
        while let Some(p) = candidates.last().cloned() {
            let raw = if p.extension().is_some_and(|e| e == "zst") {
                read_zst(&p)?
            } else {
                String::from_utf8_lossy(&std::fs::read(&p)?).into_owned()
            };
            for line in raw.lines() {
                if !line.contains(uuid) || !line.contains("\"item_completed\"") {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let item = v.pointer("/payload/item").unwrap_or(&Value::Null);
                if item.get("id").and_then(Value::as_str) == Some(uuid) {
                    return Ok(Some(rollout::item_images(
                        item.get("content").unwrap_or(&Value::Null),
                    )));
                }
            }
            let base = SessionMeta::of_text(&raw).and_then(|m| m.history_base);
            let next = base.and_then(|b| {
                self.index
                    .lock()
                    .unwrap()
                    .by_rollout_id
                    .get(&b.rollout_id)
                    .cloned()
            });
            match next {
                Some(n) if candidates.len() < 32 => candidates.push(n),
                _ => break,
            }
        }
        Ok(None)
    }
}

fn is_valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn read_zst(path: &Path) -> std::io::Result<String> {
    let bytes = zstd::stream::decode_all(std::fs::File::open(path)?)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The first line of a file (its `session_meta`).
fn first_line(path: &Path) -> std::io::Result<String> {
    use std::io::BufRead;
    let mut line = String::new();
    std::io::BufReader::new(std::fs::File::open(path)?).read_line(&mut line)?;
    Ok(line)
}

fn first_line_zst(path: &Path) -> std::io::Result<String> {
    use std::io::BufRead;
    let dec = zstd::stream::read::Decoder::new(std::fs::File::open(path)?)?;
    let mut line = String::new();
    std::io::BufReader::new(dec).read_line(&mut line)?;
    Ok(line)
}

/// A TOML key: bare when it can be, else quoted.
fn toml_key(k: &str) -> String {
    if !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        k.to_string()
    } else {
        toml_string(k)
    }
}

/// A TOML basic string (JSON's escapes are TOML's).
fn toml_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// An MCP server of Claude Code's config as a TOML inline table of Codex's
/// (`command`, `args`, `env` for stdio; `url` for HTTP).
fn mcp_server_toml(server: &Value) -> Option<String> {
    let mut fields = Vec::new();
    if let Some(cmd) = server.get("command").and_then(Value::as_str) {
        fields.push(format!("command={}", toml_string(cmd)));
        let args: Vec<String> = server
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(toml_string)
            .collect();
        fields.push(format!("args=[{}]", args.join(",")));
        if let Some(env) = server.get("env").and_then(Value::as_object) {
            let kv: Vec<String> = env
                .iter()
                .filter_map(|(k, v)| Some(format!("{}={}", toml_key(k), toml_string(v.as_str()?))))
                .collect();
            fields.push(format!("env={{{}}}", kv.join(",")));
        }
    } else if let Some(url) = server.get("url").and_then(Value::as_str) {
        fields.push(format!("url={}", toml_string(url)));
    } else {
        return None;
    }
    Some(format!("{{{}}}", fields.join(",")))
}

/// What a thread's permission mode asks of Codex: one of
/// `backends::permission_modes("codex")`. Claude Code's names, which a
/// thread may carry from a client that sends them, mean their nearest
/// Codex preset; anything unknown asks.
pub fn permissions(value: Option<&str>) -> app_server::Permissions {
    use app_server::Permissions as P;
    let p = |approval, sandbox, reviewer| P {
        approval_policy: Some(approval),
        sandbox: Some(sandbox),
        reviewer: Some(reviewer),
    };
    match value.unwrap_or("") {
        "" | "inherit" => P::default(),
        "read-only" | "plan" => p("on-request", "read-only", "user"),
        "auto" | "acceptEdits" => p("on-request", "workspace-write", "user"),
        // Claude Code's auto mode is a classifier too.
        "auto-review" => p("on-request", "workspace-write", "auto_review"),
        "full-access" | "bypassPermissions" | "dontAsk" => p("never", "danger-full-access", "user"),
        // "ask"; Claude Code's "default".
        _ => p("untrusted", "workspace-write", "user"),
    }
}

/// The model for one-off questions: naming and filing conversations.
pub const TITLE_MODEL: &str = "gpt-6-luna";

/// `codex exec` for a one-off question (the prompt on stdin): low
/// effort, read-only, no MCP servers, no session kept.
pub fn ask_args(model: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = [
        "exec",
        "--ephemeral",
        "--skip-git-repo-check",
        "--sandbox",
        "read-only",
        "-c",
        "model_reasoning_effort=\"low\"",
        "-c",
        "mcp_servers={}",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(m) = model {
        a.extend(["--model".into(), m.into()]);
    }
    a.push("-".into());
    a
}

#[async_trait]
impl AgentAdapter for CodexAdapter {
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
                        "{first} is too old; Burrow needs codex >= {}.{}.{} (run `codex update`)",
                        MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
                    ));
                }
            }
            _ => st.problems.push(format!(
                "could not run `{} --version`; install the Codex CLI (`npm install -g @openai/codex`) or set BURROW_CODEX_BIN",
                self.cfg.bin.display()
            )),
        }
        if st.version.is_some()
            && let Some((_, help)) = self.run_capture(&["--help"]).await
            && !help.contains("app-server")
        {
            st.missing_flags.push("app-server".into());
            st.problems
                .push("this codex has no `app-server` subcommand".into());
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

    /// `codex exec` on [`TITLE_MODEL`]; on the account's default model when
    /// that one is refused (its plan may not have it).
    async fn ask(&self, _instructions: &str, prompt: &str) -> anyhow::Result<String> {
        let run = |model: Option<&str>| {
            let mut cmd = self.base_command();
            cmd.args(ask_args(model)).current_dir(std::env::temp_dir());
            crate::title::run(cmd, prompt)
        };
        match run(Some(TITLE_MODEL)).await {
            Ok(t) => Ok(t),
            Err(e) => {
                tracing::debug!("codex title on {TITLE_MODEL}: {e:#}; trying its default model");
                run(None).await
            }
        }
    }

    fn locate(&self, session_id: &str, _cwd_hint: Option<&Path>) -> Option<PathBuf> {
        self.store.locate_current(session_id)
    }

    async fn read_session(
        &self,
        session_id: &str,
        cwd_hint: Option<&Path>,
    ) -> anyhow::Result<ParsedSession> {
        let path = self.locate(session_id, cwd_hint).ok_or_else(|| {
            anyhow::anyhow!(
                "Codex session {session_id} not found in {}",
                self.sessions_dir().display()
            )
        })?;
        let store = self.store.clone();
        let id = session_id.to_string();
        tokio::task::spawn_blocking(move || {
            let (mut parsed, _) = store.parse_path(&path)?;
            if let Some(n) = store.names().get(&id) {
                parsed.title = Some(rollout::prompt_title(n));
            }
            Ok(parsed)
        })
        .await?
    }

    /// A subagent's trace is its own thread's rollout (`agent_id` is the
    /// child thread's id), which listing and mirroring skip.
    async fn read_subagent(
        &self,
        _session_id: &str,
        _cwd_hint: Option<&Path>,
        agent_id: &str,
    ) -> anyhow::Result<Vec<burrow_protocol::Message>> {
        let (store, id) = (self.store.clone(), agent_id.to_string());
        tokio::task::spawn_blocking(move || {
            let path = store
                .locate_current(&id)
                .ok_or_else(|| anyhow::anyhow!("no rollout for Codex subagent {id}"))?;
            let (parsed, meta) = store.parse_path(&path)?;
            anyhow::ensure!(
                meta.is_some_and(|m| m.subagent),
                "Codex thread {id} is not a subagent's"
            );
            Ok(parsed.messages_after(None).unwrap_or_default())
        })
        .await?
    }

    async fn record_images(
        &self,
        session_id: &str,
        _cwd_hint: Option<&Path>,
        uuid: &str,
    ) -> anyhow::Result<Option<Vec<(String, String)>>> {
        let (store, id, uuid) = (self.store.clone(), session_id.to_string(), uuid.to_string());
        tokio::task::spawn_blocking(move || store.find_images(&id, &uuid)).await?
    }

    async fn launch(
        &self,
        cwd: &Path,
        launch: Launch,
        opts: RunOpts,
    ) -> anyhow::Result<LiveSession> {
        let open = match &launch {
            Launch::New => app_server::Open::New,
            Launch::Resume { session_id } => app_server::Open::Resume(session_id.clone()),
            Launch::Fork {
                parent_session_id,
                at_uuid,
            } => {
                let (store, p, a) = (
                    self.store.clone(),
                    parent_session_id.clone(),
                    at_uuid.clone(),
                );
                let last_turn =
                    tokio::task::spawn_blocking(move || store.turn_of(&p, &a)).await??;
                if last_turn.is_none() {
                    // Old sessions without turn ids: only their end can be
                    // branched from.
                    let parsed = self.read_session(parent_session_id, None).await?;
                    if parsed.last_indexable().map(|r| r.uuid.as_str()) != Some(at_uuid) {
                        anyhow::bail!(
                            "this Codex session predates turn ids; it can only be branched from its end"
                        );
                    }
                }
                app_server::Open::Fork {
                    parent: parent_session_id.clone(),
                    last_turn,
                    ephemeral: opts.no_persist,
                }
            }
        };
        let mut cmd = self.base_command();
        let args = self.args(&opts);
        tracing::debug!(bin = %self.cfg.bin.display(), ?args, cwd = %cwd.display(), ?launch, "launching codex");
        cmd.args(&args);
        app_server::launch(app_server::LaunchPlan {
            cmd,
            cwd: cwd.to_path_buf(),
            open,
            options: app_server::ThreadOptions {
                model: opts.model.clone(),
                effort: opts.effort.clone(),
                permissions: permissions(opts.permission_mode.as_deref()),
            },
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_permission_modes() {
        assert_eq!(parse_version("codex-cli 0.172.0"), Some((0, 172, 0)));
        assert!(parse_version("codex-cli 0.172.0").unwrap() >= MIN_VERSION);
        use burrow_protocol::backends;
        // Every mode the UIs offer means something.
        for (m, _) in backends::permission_modes(backends::CODEX) {
            let p = permissions(Some(m));
            match *m {
                "inherit" => assert_eq!(p, Default::default()),
                "read-only" => assert_eq!(p.sandbox, Some("read-only")),
                "ask" => assert_eq!(p.approval_policy, Some("untrusted")),
                "auto" => {
                    assert_eq!(p.sandbox, Some("workspace-write"));
                    assert_eq!(p.reviewer, Some("user"));
                }
                "auto-review" => assert_eq!(p.reviewer, Some("auto_review")),
                "full-access" => {
                    assert_eq!(p.approval_policy, Some("never"));
                    assert_eq!(p.sandbox, Some("danger-full-access"));
                }
                other => panic!("no test for Codex permissions {other}"),
            }
        }
        assert_eq!(permissions(None), Default::default());
        assert_eq!(permissions(Some("default")), permissions(Some("ask")));
        assert_eq!(
            permissions(Some("bypassPermissions")),
            permissions(Some("full-access"))
        );
        assert_eq!(permissions(Some("plan")), permissions(Some("read-only")));
    }

    #[test]
    fn args_carry_mcp_servers() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("T.json");
        std::fs::write(
            &cfg,
            r#"{"mcpServers": {"burrow": {"type": "stdio", "command": "/bin/burrowd", "args": ["mcp", "--thread", "T"], "env": {"A": "b\"c"}}}}"#,
        )
        .unwrap();
        let a = CodexAdapter::new(CodexConfig {
            bin: "codex".into(),
            ..Default::default()
        });
        let args = a.args(&RunOpts {
            mcp_configs: vec![cfg],
            ..Default::default()
        });
        assert_eq!(
            args,
            [
                "app-server",
                "-c",
                r#"mcp_servers.burrow={command="/bin/burrowd",args=["mcp","--thread","T"],env={A="b\"c"}}"#
            ]
        );
    }

    fn store() -> (tempfile::TempDir, CodexAdapter) {
        let tmp = tempfile::tempdir().unwrap();
        let a = CodexAdapter::new(CodexConfig {
            bin: "codex".into(),
            home: Some(tmp.path().to_path_buf()),
            extra_env: vec![],
        });
        (tmp, a)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn store_listing_reading_and_generations() {
        let (tmp, a) = store();
        let day = a.sessions_dir().join("2026/12/02");
        std::fs::create_dir_all(&day).unwrap();
        let id = rollout::tests::THREAD;
        let first = day.join(format!("rollout-2026-12-02T21-10-23-{id}.jsonl"));
        let sample = rollout::tests::sample();
        std::fs::write(&first, &sample).unwrap();
        // A subagent's session and a stray file are not listed.
        std::fs::write(
            day.join("rollout-2026-12-02T21-11-00-01a23861-0000-7000-8000-000000000001.jsonl"),
            "{\"timestamp\":\"2026-12-02T20:11:00.000Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"01a23861-0000-7000-8000-000000000001\",\"cwd\":\"/w\",\"source\":{\"subagent\":{\"other\":\"guardian\"}}}}\n",
        )
        .unwrap();
        std::fs::write(day.join("notes.txt"), "x").unwrap();
        let list = a.scan_sessions();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].session_id, id);
        assert_eq!(list[0].cwd, "/w/p");
        assert_eq!(list[0].title, "Create hello.txt");
        assert_eq!(list[0].message_count, 2);
        // Codex's own name for it wins.
        std::fs::write(
            tmp.path().join("session_index.jsonl"),
            format!("{{\"id\":\"{id}\",\"thread_name\":\"Hello file\"}}\n"),
        )
        .unwrap();
        assert_eq!(a.scan_sessions()[0].title, "Hello file");
        let p = a.read_session(id, None).await.unwrap();
        assert_eq!(p.title.as_deref(), Some("Hello file"));
        assert_eq!(p.chain.len(), 11);
        assert_eq!(
            a.store.turn_of(id, "msg_1").unwrap().as_deref(),
            Some("turn-1")
        );
        assert_eq!(a.session_of_path(&first).as_deref(), Some(id));
        assert_eq!(a.session_of_path(&day.join("notes.txt")), None);

        // A revert: a new generation continuing the first turn.
        let cut = sample.find("{\"timestamp\":\"2026-12-02T20:10:09").unwrap();
        let generation = "01a23863-7dca-78c3-9ea0-3c2aecb04e37";
        let second = day.join(format!(
            "rollout-2026-12-02T21-12-54-{id}_{generation}.jsonl"
        ));
        std::fs::write(
            &second,
            format!(
                "{{\"timestamp\":\"2026-12-02T20:12:54.000Z\",\"ordinal\":9,\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/w/p\",\"history_mode\":\"paginated\",\"history_base\":{{\"thread_id\":\"{id}\",\"end_ordinal_exclusive\":9,\"end_byte_offset\":{cut}}}}}}}\n\
                 {{\"timestamp\":\"2026-12-02T20:12:55.000Z\",\"ordinal\":10,\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"turn-9\"}}}}\n\
                 {{\"timestamp\":\"2026-12-02T20:12:56.000Z\",\"ordinal\":11,\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"turn_id\":\"turn-9\",\"item\":{{\"type\":\"UserMessage\",\"id\":\"u9\",\"content\":[{{\"type\":\"text\",\"text\":\"Edited\"}}]}}}}}}\n"
            ),
        )
        .unwrap();
        // The watcher's path makes it current at once, within the scan's TTL.
        a.store.refresh_index(false);
        assert_eq!(a.session_of_path(&second).as_deref(), Some(id));
        assert_eq!(a.locate(id, None), Some(second.clone()));
        let p = a.read_session(id, None).await.unwrap();
        let uuids: Vec<&str> = p.chain.iter().map(|r| r.uuid.as_str()).collect();
        assert_eq!(
            uuids,
            [
                "u1",
                "rs_1",
                "exec-1",
                "exec-1:out",
                "exec-2",
                "exec-2:out",
                "msg_1",
                "u9"
            ]
        );
        assert_eq!(
            a.store.turn_of(id, "u9").unwrap().as_deref(),
            Some("turn-9")
        );
        // Found in the rollout it continues.
        assert_eq!(
            a.store.turn_of(id, "msg_1").unwrap().as_deref(),
            Some("turn-1")
        );
        let list = a.scan_sessions();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].path, second);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn compressed_rollouts() {
        let (_tmp, a) = store();
        let day = a.sessions_dir().join("2026/03/28");
        std::fs::create_dir_all(&day).unwrap();
        let id = rollout::tests::THREAD;
        let path = day.join(format!("rollout-2026-03-28T21-58-47-{id}.jsonl.zst"));
        let packed = zstd::stream::encode_all(rollout::tests::sample().as_bytes(), 3).unwrap();
        std::fs::write(&path, packed).unwrap();
        assert_eq!(a.scan_sessions().len(), 1);
        let p = a.read_session(id, None).await.unwrap();
        assert_eq!(p.chain.len(), 11);
        assert_eq!(
            a.store.turn_of(id, "u2").unwrap().as_deref(),
            Some("turn-2")
        );
    }
}
