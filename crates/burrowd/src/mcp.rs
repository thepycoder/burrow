//! Read-only MCP server over stdio (SPEC §6.9): `burrowd mcp --thread <id>`,
//! or `burrowd mcp --agent <backend> [--profile work|hobby]` for an agent
//! started outside Burrow.
//!
//! Every Burrow-launched agent (`claude` via `--mcp-config`, `copilot` via
//! `--additional-mcp-config`, `codex` as a `-c mcp_servers.burrow`
//! override, `agy` as an ACP `mcpServers` entry) gets it, in addition to
//! the user's own servers. Tools:
//! * `burrow_topics()` — the user's topics, latest first, with their briefs.
//! * `burrow_topic(topic?)` — a topic's sessions and their branches (this
//!   thread's topic by default).
//! * `burrow_sessions(...)` — recent sessions across topics, filtered.
//! * `burrow_search(query, ...)` — sessions whose titles or text match.
//! * `burrow_tree(id?)` — a thread's tree (this one's by default): ids,
//!   parent, quote, title, state, colour.
//! * `burrow_read_thread(id, max_chars?, offset?, tools?)` — a thread's
//!   transcript as text, in pages.
//!
//! Work sessions stay out of the view of agents that aren't cleared for
//! work, as everywhere in Burrow ([`Access`], docs/PROFILES.md). With work
//! windows on, the lists keep to the caller's own side unless asked for
//! another (`profile`).
//!
//! JSON-RPC 2.0, one message per line. Reads burrow.db read-only and the
//! session JSONL; never writes.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use burrow_adapter::AgentAdapter;
use burrow_adapter::antigravity::{AntigravityAdapter, AntigravityConfig};
use burrow_adapter::claude::{ClaudeAdapter, ClaudeConfig};
use burrow_adapter::codex::{CodexAdapter, CodexConfig};
use burrow_adapter::copilot::{CopilotAdapter, CopilotConfig};
use burrow_adapter::opencode::{OpencodeAdapter, OpencodeConfig};
use std::collections::HashMap;

use burrow_protocol::{Thread, Topic, TopicStatus, backends};
use chrono::{Local, TimeZone};
use serde_json::{Value, json};

use crate::access::Access;
use crate::core::thread_view;
use crate::store::Store;

/// The server's instructions: how Burrow is built and which tool answers
/// what (docs/CONCLUSIONS.md, the primer).
const INSTRUCTIONS: &str = "Read-only access to the user's Burrow sessions, whichever agent ran them. \
How Burrow is built: a session is a tree of threads. The user branches a thread by selecting a passage \
of it (a passage branch, about that passage only) or at the end of a turn (a checkpoint branch, one \
direction from there); branches nest. Sessions are filed under topics (a project, a repair, a purchase). \
A branch may write a conclusion for the thread above it, and the user may mark it for that thread: \
a note in front of the user's message then names the marked branches, with each new conclusion in \
full. Which tool answers what: burrow_tree, the tree this conversation is in (with each branch's \
state, and which are marked or concluded); burrow_read_conclusion, a branch's conclusion only; \
burrow_read_thread, any thread's text; burrow_topic and burrow_topics, what else was done on a \
subject; burrow_search and burrow_sessions, earlier work anywhere. To pick up earlier work, search \
for it or list its topic's sessions, then read the relevant threads.";

/// Who is asking.
#[derive(Debug, Clone)]
pub enum Caller {
    /// The agent of a Burrow thread.
    Thread(String),
    /// An agent started outside Burrow, on the given side.
    Agent { backend: String, work: bool },
}

pub struct McpServer {
    caller: Caller,
    db_path: PathBuf,
    access: Access,
    adapter: ClaudeAdapter,
    copilot: CopilotAdapter,
    codex: CodexAdapter,
    antigravity: AntigravityAdapter,
    opencode: OpencodeAdapter,
}

/// Where the agent's session stores are; `None`: the default ones.
#[derive(Debug, Clone, Default)]
pub struct Homes {
    pub claude_config_dir: Option<PathBuf>,
    pub copilot_home: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub gemini_home: Option<PathBuf>,
    pub opencode_data_dir: Option<PathBuf>,
}

const DEFAULT_MAX_CHARS: usize = 20_000;
/// Results listed by burrow_sessions and burrow_search unless asked.
const DEFAULT_LIMIT: usize = 20;
/// How far back burrow_search reads transcripts, unless asked.
const SEARCH_DAYS: i64 = 90;
/// Transcripts burrow_search reads at most, the latest first.
const SEARCH_READS: usize = 400;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// What the caller may see.
struct View {
    /// The threads it may read.
    threads: Vec<Thread>,
    /// Its agent.
    me: String,
    /// Its side.
    side: bool,
    /// Its thread, if it has one.
    this: Option<String>,
    /// The topics it may be told of.
    topics: Vec<Topic>,
    /// Their briefs.
    statuses: HashMap<String, TopicStatus>,
}

impl View {
    fn thread(&self, id: &str) -> Option<&Thread> {
        self.threads.iter().find(|t| t.id == id)
    }

    fn topic_name(&self, id: Option<&str>) -> Option<&str> {
        let id = id?;
        self.topics
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.name.as_str())
    }

    /// This thread's topic: its tree's (only roots are filed).
    fn my_topic(&self) -> Option<String> {
        let me = self.thread(self.this.as_deref()?)?;
        let root = self.thread(&me.tree_id).unwrap_or(me);
        root.topic.clone()
    }

    fn is_mine(&self, t: &Thread) -> bool {
        self.this.as_deref() == Some(t.id.as_str())
    }
}

impl McpServer {
    pub fn new(caller: Caller, data_dir: &Path, homes: Homes) -> Self {
        let access = match crate::config::load(data_dir) {
            Ok(Some(f)) => f.access(),
            Ok(None) => Access::default(),
            Err(e) => {
                // The strict default: Copilot and Codex cleared, as always.
                eprintln!("burrowd mcp: config.toml: {e:#}");
                Access::default()
            }
        };
        Self::with_access(caller, data_dir, homes, access)
    }

    pub fn with_access(caller: Caller, data_dir: &Path, homes: Homes, access: Access) -> Self {
        let cfg = ClaudeConfig {
            config_dir: homes.claude_config_dir,
            ..ClaudeConfig::default()
        };
        Self {
            caller,
            db_path: data_dir.join("burrow.db"),
            access,
            adapter: ClaudeAdapter::new(cfg),
            copilot: CopilotAdapter::new(CopilotConfig {
                home: homes.copilot_home,
                ..CopilotConfig::default()
            }),
            codex: CodexAdapter::new(CodexConfig {
                home: homes.codex_home,
                ..CodexConfig::default()
            }),
            antigravity: AntigravityAdapter::new(AntigravityConfig {
                home: homes.gemini_home,
                ..AntigravityConfig::default()
            }),
            opencode: OpencodeAdapter::new(OpencodeConfig {
                data_dir: homes.opencode_data_dir,
                ..OpencodeConfig::default()
            }),
        }
    }

    /// Everything the caller may see. The one place that decides it:
    /// [`Access::may_read`] on every thread, topic and brief.
    fn view(&self) -> Result<View> {
        let store = Store::open_readonly(&self.db_path)?;
        let all = store.load_threads()?;
        let (me, side, this) = match &self.caller {
            Caller::Thread(id) => {
                let t = all
                    .iter()
                    .find(|t| &t.id == id)
                    .context("this thread is not in burrow.db")?;
                (t.backend.clone(), t.work, Some(id.clone()))
            }
            Caller::Agent { backend, work } => (backend.clone(), *work, None),
        };
        let threads: Vec<Thread> = all
            .into_iter()
            // A navigator's own threads (docs/NAVIGATOR.md) are nobody's.
            .filter(|t| self.access.may_see(&me, t) && !t.is_navigator())
            .collect();
        let topics: Vec<Topic> = store
            .topics()?
            .into_iter()
            .filter(|t| self.access.may_read(&me, t.work))
            .collect();
        let statuses = store
            .statuses()?
            .into_iter()
            .map(|(s, _)| s)
            .filter(|s| topics.iter().any(|t| t.id == s.topic))
            .map(|s| (s.topic.clone(), s))
            .collect();
        Ok(View {
            threads,
            me,
            side,
            this,
            topics,
            statuses,
        })
    }

    /// Which sides a list shows: with work windows on, the caller's own
    /// unless `profile` asks for "work", "hobby" or "all"; without them,
    /// all it may see. (What it may not see is out of the view already.)
    fn scope(&self, v: &View, profile: &str) -> Result<[bool; 2]> {
        let (hobby, work) = match profile.trim().to_ascii_lowercase().as_str() {
            "" if self.access.windows() => (!v.side, v.side),
            "" | "all" => (true, true),
            "work" => (false, true),
            "hobby" => (true, false),
            other => anyhow::bail!("profile is \"work\", \"hobby\" or \"all\", not {other:?}"),
        };
        if work && !self.access.may_read(&v.me, true) && !hobby {
            anyhow::bail!("this agent isn't cleared for work sessions");
        }
        Ok([hobby, work])
    }

    fn in_scope(scope: [bool; 2], work: bool) -> bool {
        scope[work as usize]
    }

    /// The sessions (trees) of `topic` (`None`: those without one), latest
    /// first, each with its threads and when it was last active.
    fn sessions<'a>(threads: &'a [Thread], topic: Option<&str>) -> Vec<(i64, Vec<&'a Thread>)> {
        let mut trees: HashMap<&str, Vec<&Thread>> = HashMap::new();
        for t in threads.iter().filter(|t| t.is_root() && !t.archived) {
            if t.topic.as_deref() == topic {
                trees.insert(t.tree_id.as_str(), Vec::new());
            }
        }
        Self::fill(threads, trees)
    }

    /// Every tree whose root passes `keep`, as [`Self::sessions`].
    fn trees_where(threads: &[Thread], keep: impl Fn(&Thread) -> bool) -> Vec<(i64, Vec<&Thread>)> {
        let trees = threads
            .iter()
            .filter(|t| t.is_root() && !t.archived && keep(t))
            .map(|t| (t.tree_id.as_str(), Vec::new()))
            .collect();
        Self::fill(threads, trees)
    }

    fn fill<'a>(
        threads: &'a [Thread],
        mut trees: HashMap<&'a str, Vec<&'a Thread>>,
    ) -> Vec<(i64, Vec<&'a Thread>)> {
        for t in threads.iter().filter(|t| !t.archived) {
            if let Some(tree) = trees.get_mut(t.tree_id.as_str()) {
                tree.push(t);
            }
        }
        let mut out: Vec<(i64, Vec<&Thread>)> = trees
            .into_values()
            .filter(|tree| !tree.is_empty())
            .map(|tree| (tree.iter().map(|t| t.updated_at).max().unwrap_or(0), tree))
            .collect();
        out.sort_by_key(|(at, tree)| std::cmp::Reverse((*at, tree[0].tree_id.clone())));
        out
    }

    pub fn tool_topics(&self, profile: &str) -> Result<String> {
        let v = self.view()?;
        let scope = self.scope(&v, profile)?;
        let threads: Vec<Thread> = v
            .threads
            .iter()
            .filter(|t| Self::in_scope(scope, t.work))
            .cloned()
            .collect();
        let mine = v.my_topic();
        let mut rows: Vec<(i64, String)> = Vec::new();
        for t in v.topics.iter().filter(|t| Self::in_scope(scope, t.work)) {
            let sessions = Self::sessions(&threads, Some(&t.id));
            let latest = sessions.first().map_or(t.created_at, |s| s.0);
            let marker = if mine.as_deref() == Some(t.id.as_str()) {
                "*"
            } else {
                "-"
            };
            let mut row = format!(
                "{marker} topic={} name={:?}{} sessions={} last_active={}\n",
                t.id,
                t.name,
                self.side_label(t.work),
                sessions.len(),
                when(latest)
            );
            if let Some(st) = v.statuses.get(&t.id).filter(|s| !s.lines.is_empty()) {
                let brief: Vec<&str> = st.lines.iter().map(|l| l.text.as_str()).collect();
                row.push_str(&format!("  brief: {}\n", brief.join(" ")));
            }
            rows.push((latest, row));
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.0));
        let mut out = String::from(
            "The user's topics in Burrow: each groups the sessions about one subject, the most recently active first. The topic of this conversation is marked with *. A brief is a short status written from the topic's latest sessions.\n",
        );
        out.push_str(&self.scope_note(&v, scope));
        out.push('\n');
        for (_, row) in rows {
            out.push_str(&row);
        }
        let loose = Self::sessions(&threads, None).len();
        if loose > 0 {
            out.push_str(&format!(
                "\n{loose} sessions have no topic: burrow_topic(\"none\") lists them.\n"
            ));
        }
        out.push_str("\nUse burrow_topic(topic) to list a topic's sessions, burrow_search(query) to find sessions by what was said.\n");
        Ok(out)
    }

    /// " (work)" / " (hobby)" beside a topic or session, with work windows
    /// on; nothing without them.
    fn side_label(&self, work: bool) -> &'static str {
        match (self.access.windows(), work) {
            (false, _) => "",
            (true, true) => " profile=work",
            (true, false) => " profile=hobby",
        }
    }

    /// A line on what a list covers, with work windows on.
    fn scope_note(&self, v: &View, scope: [bool; 2]) -> String {
        if !self.access.windows() {
            return String::new();
        }
        let shown = match scope {
            [true, true] => "both profiles",
            [false, true] => "the work profile",
            _ => "the hobby profile",
        };
        let other = if self.access.may_read(&v.me, true) {
            " Pass profile=\"all\" (or \"work\", \"hobby\") for others."
        } else {
            ""
        };
        format!(
            "Listed: {shown}; this conversation is in the {} profile.{other}\n",
            if v.side { "work" } else { "hobby" }
        )
    }

    /// `topic`: an id or a name; empty, this thread's; "none", sessions
    /// without one.
    pub fn tool_topic(&self, topic: &str, profile: &str) -> Result<String> {
        /// Branches listed under a session before "and N more".
        const BRANCHES: usize = 12;
        let v = self.view()?;
        let scope = self.scope(&v, profile)?;
        let topic = topic.trim();
        let found = if topic.is_empty() {
            match &v.my_topic() {
                Some(id) => Some(
                    v.topics
                        .iter()
                        .find(|t| &t.id == id)
                        .context("this conversation's topic can't be listed")?,
                ),
                None => None,
            }
        } else if topic.eq_ignore_ascii_case("none") {
            None
        } else {
            let lower = topic.to_lowercase();
            // An id, then a name, of the sides listed first.
            let mut order: Vec<&Topic> = v.topics.iter().collect();
            order.sort_by_key(|t| !Self::in_scope(scope, t.work));
            Some(
                order
                    .iter()
                    .find(|t| t.id == topic)
                    .or_else(|| order.iter().find(|t| t.name.to_lowercase() == lower))
                    .or_else(|| {
                        order
                            .iter()
                            .find(|t| t.name.to_lowercase().contains(&lower))
                    })
                    .copied()
                    .context("no topic with that id or name; burrow_topics() lists them")?,
            )
        };
        let mut out = match found {
            Some(t) => format!(
                "Topic {:?} (topic={}){}\n",
                t.name,
                t.id,
                self.side_label(t.work)
            ),
            None => "Sessions without a topic\n".to_string(),
        };
        if let Some(st) = found.and_then(|t| v.statuses.get(&t.id)) {
            for l in &st.lines {
                out.push_str(&format!("brief: {} (from {})\n", l.text, l.thread));
            }
        }
        out.push_str(
            "\nIts sessions, the most recently active first (this conversation is marked with *). Each is a tree: a main thread and the branches forked from passages of it.\n\n",
        );
        // A topic holds one side; loose sessions are listed by scope.
        let threads: Vec<Thread> = v
            .threads
            .iter()
            .filter(|t| found.is_some() || Self::in_scope(scope, t.work))
            .cloned()
            .collect();
        let sessions = Self::sessions(&threads, found.map(|t| t.id.as_str()));
        if sessions.is_empty() {
            out.push_str("(none)\n");
        }
        for (latest, tree) in &sessions {
            let Some(root) = tree.iter().find(|t| t.is_root()) else {
                continue;
            };
            let marker = if tree.iter().any(|t| v.is_mine(t)) {
                "*"
            } else {
                "-"
            };
            out.push_str(&format!(
                "{marker} id={} title={:?} agent={} state={} last_active={} branches={}\n",
                root.id,
                root.title.as_deref().unwrap_or("Untitled"),
                root.backend,
                root.state.as_str(),
                when(*latest),
                tree.len() - 1,
            ));
            if let Some(l) = &root.last_answer_line {
                out.push_str(&format!("    last answer: {:?}\n", excerpt(l, 160)));
            }
            let mut branches: Vec<&&Thread> = tree.iter().filter(|t| !t.is_root()).collect();
            branches.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
            for b in branches.iter().take(BRANCHES) {
                out.push_str(&format!(
                    "    branch id={} state={} {:?}\n",
                    b.id,
                    b.state.as_str(),
                    excerpt(about(b), 120)
                ));
            }
            if branches.len() > BRANCHES {
                out.push_str(&format!(
                    "    and {} more: burrow_tree({}) shows them all\n",
                    branches.len() - BRANCHES,
                    root.id
                ));
            }
        }
        out.push_str(
            "\nUse burrow_tree(id) for a session's whole tree, burrow_read_thread(id) to read a thread.\n",
        );
        Ok(out)
    }

    /// Recent sessions across topics, filtered.
    pub fn tool_sessions(&self, f: &Filter) -> Result<String> {
        let v = self.view()?;
        let scope = self.scope(&v, &f.profile)?;
        let since = f.since(now_ms());
        let topic_ids = self.topic_filter(&v, &f.topic)?;
        let sessions = Self::trees_where(&v.threads, |t| {
            Self::in_scope(scope, t.work) && f.keeps(t, &topic_ids)
        });
        let sessions: Vec<_> = sessions
            .into_iter()
            .filter(|(at, _)| since.is_none_or(|s| *at >= s))
            .collect();
        let mut out = format!(
            "{} sessions match, the most recently active first{}.\n",
            sessions.len(),
            if sessions.len() > f.limit {
                format!(" (the first {} shown; pass limit for more)", f.limit)
            } else {
                String::new()
            }
        );
        out.push_str(&self.scope_note(&v, scope));
        out.push('\n');
        for (latest, tree) in sessions.iter().take(f.limit) {
            let Some(root) = tree.iter().find(|t| t.is_root()) else {
                continue;
            };
            self.session_row(&mut out, &v, root, *latest, tree.len() - 1);
        }
        out.push_str(
            "\nUse burrow_read_thread(id) to read one, burrow_tree(id) for its branches.\n",
        );
        Ok(out)
    }

    fn session_row(&self, out: &mut String, v: &View, root: &Thread, latest: i64, branches: usize) {
        let marker = if v.is_mine(root) { "*" } else { "-" };
        out.push_str(&format!(
            "{marker} id={} title={:?} agent={}{} state={} last_active={} folder={} topic={:?} branches={branches}\n",
            root.id,
            root.title.as_deref().unwrap_or("Untitled"),
            root.backend,
            self.side_label(root.work),
            root.state.as_str(),
            when(latest),
            root.cwd,
            v.topic_name(root.topic.as_deref()).unwrap_or("none"),
        ));
        if let Some(l) = &root.last_answer_line {
            out.push_str(&format!("    last answer: {:?}\n", excerpt(l, 160)));
        }
    }

    /// The topics a `topic` filter names (by id or a part of the name).
    fn topic_filter(&self, v: &View, topic: &str) -> Result<Option<Vec<String>>> {
        let topic = topic.trim();
        if topic.is_empty() {
            return Ok(None);
        }
        if topic.eq_ignore_ascii_case("none") {
            return Ok(Some(vec![String::new()]));
        }
        let lower = topic.to_lowercase();
        let ids: Vec<String> = v
            .topics
            .iter()
            .filter(|t| t.id == topic || t.name.to_lowercase().contains(&lower))
            .map(|t| t.id.clone())
            .collect();
        anyhow::ensure!(
            !ids.is_empty(),
            "no topic with that id or name; burrow_topics() lists them"
        );
        Ok(Some(ids))
    }

    /// Sessions whose title, question, last answer, folder or topic, or
    /// whose text, has every word of `query`.
    pub async fn tool_search(&self, query: &str, f: &Filter, full_text: bool) -> Result<String> {
        use futures::StreamExt;
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|w| w.trim_matches('"').to_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        anyhow::ensure!(!terms.is_empty(), "give a query: one or more words");
        let v = self.view()?;
        let scope = self.scope(&v, &f.profile)?;
        let now = now_ms();
        let since = f.since(now);
        let topic_ids = self.topic_filter(&v, &f.topic)?;
        // The threads it may search, the latest first.
        let mut threads: Vec<&Thread> = v
            .threads
            .iter()
            .filter(|t| !t.archived && Self::in_scope(scope, t.work))
            .filter(|t| {
                let root = v.thread(&t.tree_id).unwrap_or(t);
                f.keeps(root, &topic_ids)
            })
            .filter(|t| since.is_none_or(|s| t.updated_at >= s))
            .collect();
        threads.sort_by_key(|t| std::cmp::Reverse((t.updated_at, t.id.clone())));
        let has_all = |hay: &str| {
            let hay = hay.to_lowercase();
            terms.iter().all(|w| hay.contains(w))
        };
        // Each thread that matches → where.
        let mut hits: Vec<(&Thread, String)> = Vec::new();
        let mut rest: Vec<&Thread> = Vec::new();
        for t in &threads {
            let root = v.thread(&t.tree_id).unwrap_or(t);
            let meta = format!(
                "{} {} {} {} {}",
                t.title.as_deref().unwrap_or(""),
                t.question.as_deref().unwrap_or(""),
                t.last_answer_line.as_deref().unwrap_or(""),
                t.cwd,
                v.topic_name(root.topic.as_deref()).unwrap_or(""),
            );
            if has_all(&meta) {
                hits.push((t, "title or summary".into()));
            } else {
                rest.push(t);
            }
        }
        let mut read = 0;
        let window = since.unwrap_or(now - SEARCH_DAYS * DAY_MS);
        if full_text {
            let todo: Vec<&Thread> = rest
                .into_iter()
                .filter(|t| t.updated_at >= window && !t.session_id.is_empty())
                .take(SEARCH_READS)
                .collect();
            read = todo.len();
            let terms = &terms;
            let found: Vec<Option<(&Thread, String)>> = futures::stream::iter(todo)
                .map(|t| async move {
                    let text = self.render(t, true).await.ok()?;
                    snippet(&text, terms).map(|s| (t, s))
                })
                .buffered(8)
                .collect()
                .await;
            hits.extend(found.into_iter().flatten());
        }
        hits.sort_by_key(|(t, _)| std::cmp::Reverse((t.updated_at, t.id.clone())));
        let mut out = format!(
            "{} threads match {:?}, the most recently active first{}.\n",
            hits.len(),
            terms.join(" "),
            if hits.len() > f.limit {
                format!(" (the first {} shown; pass limit for more)", f.limit)
            } else {
                String::new()
            }
        );
        if full_text {
            out.push_str(&format!(
                "Text searched: the {read} latest threads active since {} that didn't match by title; pass since_days to go further back.\n",
                when(window).split(" (").next().unwrap_or("")
            ));
        }
        out.push_str(&self.scope_note(&v, scope));
        out.push('\n');
        for (t, at) in hits.iter().take(f.limit) {
            let root = v.thread(&t.tree_id).unwrap_or(t);
            let kind = if t.is_root() {
                String::new()
            } else {
                format!(" branch of session {}", root.id)
            };
            out.push_str(&format!(
                "- id={} title={:?} agent={}{}{kind} last_active={} topic={:?}\n    match: {}\n",
                t.id,
                t.title.as_deref().unwrap_or_else(|| about(t)),
                t.backend,
                self.side_label(t.work),
                when(t.updated_at),
                v.topic_name(root.topic.as_deref()).unwrap_or("none"),
                at,
            ));
        }
        out.push_str(
            "\nUse burrow_read_thread(id) to read a thread (offset= to page through it).\n",
        );
        Ok(out)
    }

    /// The tree `id` is in (this thread's when empty).
    pub fn tool_tree(&self, id: &str) -> Result<String> {
        let v = self.view()?;
        let id = match (id.trim(), &v.this) {
            ("", Some(this)) => this.clone(),
            ("", None) => anyhow::bail!("give a thread id (burrow_sessions lists them)"),
            (id, _) => id.to_string(),
        };
        let tree_id = v
            .thread(&id)
            .context("no thread with that id (burrow_topic lists sessions)")?
            .tree_id
            .clone();
        let tree: Vec<Thread> = v
            .threads
            .iter()
            .filter(|t| t.tree_id == tree_id)
            .cloned()
            .collect();
        let mut out = String::from(
            "Burrow thread tree (you are marked with *). Each branch was forked from a quoted passage of its parent, or continued on another agent.\n\n",
        );
        if let Some(root) = tree.iter().find(|t| t.is_root()) {
            out.insert_str(
                0,
                &format!(
                    "Session {:?}\n",
                    root.title.as_deref().unwrap_or("Untitled")
                ),
            );
        }
        fn walk(out: &mut String, all: &[Thread], parent: Option<&str>, depth: usize, me: &str) {
            for t in all.iter().filter(|t| t.parent_id.as_deref() == parent) {
                let marker = if t.id == me { "*" } else { "-" };
                out.push_str(&format!(
                    "{}{} id={} agent={} state={} color={}\n",
                    "  ".repeat(depth),
                    marker,
                    t.id,
                    t.backend,
                    t.state.as_str(),
                    t.color.as_deref().unwrap_or("none")
                ));
                let pad = "  ".repeat(depth + 1);
                if let Some(a) = t.anchor.as_ref().filter(|a| a.checkpoint) {
                    let q = t.question.as_deref().unwrap_or("");
                    // Empty while it waits for the running turn to end.
                    let after = match a.message_uuid.as_str() {
                        "" => "the running turn".to_string(),
                        m => format!("turn of {m}"),
                    };
                    out.push_str(&format!(
                        "{pad}checkpoint branch (after {after}), question: {:?}\n",
                        excerpt(q, 200)
                    ));
                } else if let Some(a) = &t.anchor {
                    out.push_str(&format!("{pad}quote: {:?}\n", excerpt(&a.quote, 200)));
                } else if let Some(title) = &t.title {
                    out.push_str(&format!("{pad}title: {title:?}\n"));
                }
                let mut marks = Vec::new();
                if t.marked {
                    marks.push("marked for its parent");
                }
                match &t.conclusion {
                    Some(c) if c.stale => marks.push("concluded, then went on"),
                    Some(_) => marks.push("concluded"),
                    None => {}
                }
                if !marks.is_empty() {
                    out.push_str(&format!("{pad}{}\n", marks.join(", ")));
                }
                walk(out, all, Some(&t.id), depth + 1, me);
            }
        }
        walk(
            &mut out,
            &tree,
            None,
            0,
            v.this.as_deref().unwrap_or_default(),
        );
        out.push_str("\nUse burrow_read_conclusion(id) for a concluded branch's conclusion, burrow_read_thread(id) to read a branch.\n");
        Ok(out)
    }

    /// A thread's transcript as text. `tools`: with the tool calls and
    /// (excerpts of) their results.
    async fn render(&self, t: &Thread, tools: bool) -> Result<String> {
        let agent: &dyn AgentAdapter = match t.backend.as_str() {
            backends::COPILOT => &self.copilot,
            backends::CODEX => &self.codex,
            backends::ANTIGRAVITY => &self.antigravity,
            backends::OPENCODE => &self.opencode,
            _ => &self.adapter,
        };
        let parsed = agent
            .read_session(&t.session_id, Some(Path::new(&t.cwd)))
            .await?;
        let mut out = String::new();
        match &t.anchor {
            Some(a) if a.checkpoint => out.push_str(&format!(
                "[Checkpoint branch of {}, forked at the end of a turn]\n\n",
                a.parent_id
            )),
            Some(a) => out.push_str(&format!(
                "[Branch of {} from the passage: {:?}]\n\n",
                a.parent_id, a.quote
            )),
            None => {}
        }
        out.push_str(&crate::handover::transcript_text(
            &thread_view(t, &parsed),
            tools,
        ));
        Ok(out)
    }

    /// `offset`: the character to start at (`None`: the end's last
    /// `max_chars`, where the latest findings are).
    pub async fn tool_read(
        &self,
        id: &str,
        max_chars: usize,
        offset: Option<usize>,
        tools: bool,
    ) -> Result<String> {
        let v = self.view()?;
        let t = v
            .thread(id)
            .context("no thread with that id (burrow_tree and burrow_topic list them)")?;
        if t.session_id.is_empty() {
            return Ok("(this thread has not started yet)".into());
        }
        let text = self.render(t, tools).await?;
        Ok(page(&text, max_chars.max(1), offset))
    }
    /// A branch's conclusion (docs/CONCLUSIONS.md).
    pub fn tool_conclusion(&self, id: &str) -> Result<String> {
        let v = self.view()?;
        let t = v
            .thread(id)
            .context("no thread with that id (burrow_tree lists them)")?;
        let Some(c) = &t.conclusion else {
            anyhow::bail!("this thread has no conclusion; burrow_read_thread reads it all");
        };
        let mut out = format!("Conclusion of branch {}", t.id);
        if let Some(title) = t.title.as_deref().filter(|t| !t.trim().is_empty()) {
            out.push_str(&format!(" ({title:?})"));
        }
        if c.stale {
            out.push_str(", written before the branch's latest turns");
        }
        out.push_str(&format!(":\n\n{}\n", c.text.trim()));
        Ok(out)
    }

    /// The tools, as `tools/list` gives them. `profile` arguments only
    /// with work windows on.
    fn tools(&self) -> Value {
        let profile = json!({ "type": "string", "enum": ["work", "hobby", "all"], "description": "Which profile's sessions to list. Default: this conversation's." });
        let with_profile = |mut props: Value| {
            if self.access.windows() {
                props["profile"] = profile.clone();
            }
            props
        };
        let filters = |mut props: Value| {
            for (k, d) in [
                (
                    "agent",
                    "Only sessions on this agent: claude, codex, copilot, antigravity or opencode.",
                ),
                ("folder", "Only sessions whose folder contains this text."),
                (
                    "topic",
                    "Only sessions in this topic (id or part of its name; \"none\": without one).",
                ),
                (
                    "state",
                    "Only sessions in this state: idle, running, needs_input or error.",
                ),
            ] {
                props[k] = json!({ "type": "string", "description": d });
            }
            props["since_days"] = json!({ "type": "integer", "description": "Only sessions active in the last N days." });
            props["limit"] =
                json!({ "type": "integer", "description": "How many to list. Default 20." });
            with_profile(props)
        };
        json!([
            {
                "name": "burrow_search",
                "description": "Search the user's Burrow sessions (any agent's) by what was said: every word of the query must appear in a thread's title, summary, folder, topic or text. Gives the matching threads, latest first, with a snippet. Use it to find earlier work on something before reading threads.",
                "inputSchema": {
                    "type": "object",
                    "properties": filters(json!({
                        "query": { "type": "string", "description": "Words that must all appear (case-insensitive)." },
                        "full_text": { "type": "boolean", "description": "Also read the transcripts (the latest 400 threads within since_days, default 90 days). Default true; false matches titles and summaries only, at once." }
                    })),
                    "required": ["query"]
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "burrow_sessions",
                "description": "List the user's recent Burrow sessions across topics and agents, the most recently active first: id, title, agent, state, folder, topic and last answer. Filter by agent, folder, topic, state or age.",
                "inputSchema": { "type": "object", "properties": filters(json!({})) },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "burrow_tree",
                "description": "List a Burrow branch tree: every thread's id, agent, parent, the quoted passage it branched from, state and colour. Without an id, the tree this conversation belongs to.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Any thread id of the tree (from burrow_topic). Default: this conversation." }
                    }
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "burrow_read_thread",
                "description": "Read a Burrow thread (a session or a branch of one) as text: user and assistant messages, tool calls summarised. Long threads come in pages: without offset the end, with offset from that character on.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Thread id from burrow_tree, burrow_topic, burrow_sessions or burrow_search" },
                        "max_chars": { "type": "integer", "description": "Page size in characters. Default 20000." },
                        "offset": { "type": "integer", "description": "Start at this character (0: the beginning). Default: the last max_chars." },
                        "tools": { "type": "boolean", "description": "Include tool calls and their results. Default true." }
                    },
                    "required": ["id"]
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "burrow_read_conclusion",
                "description": "Read a Burrow branch's conclusion: what the branch found or decided, written by the branch itself for the thread above it. Cheaper than burrow_read_thread when that is all you need.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "The branch's thread id (from burrow_tree, or a note about marked branches)" }
                    },
                    "required": ["id"]
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "burrow_topics",
                "description": "List the user's topics: each groups their sessions about one subject (a project, a purchase, a repair). Gives each topic's id, name, number of sessions, when it was last active and a short status brief; marks this conversation's topic.",
                "inputSchema": { "type": "object", "properties": with_profile(json!({})) },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "burrow_topic",
                "description": "List the sessions of one topic, the most recently active first: each session's id, title, agent, state, last answer and its branches, plus the topic's status brief. Use it to gather what was done on a subject before reading threads.",
                "inputSchema": {
                    "type": "object",
                    "properties": with_profile(json!({
                        "topic": { "type": "string", "description": "Topic id or name (from burrow_topics); \"none\" for sessions without a topic. Default: this conversation's topic." }
                    }))
                },
                "annotations": { "readOnlyHint": true }
            }
        ])
    }

    async fn handle(&self, req: &Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let result: Result<Value, (i64, String)> = match method {
            "initialize" => {
                let pv = req
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2025-06-18");
                Ok(json!({
                    "protocolVersion": pv,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "burrow", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": self.tools() })),
            "tools/call" => {
                let name = req
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = req
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or(json!({}));
                let str_arg = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
                let num_arg = |k: &str| args.get(k).and_then(Value::as_u64).map(|n| n as usize);
                let bool_arg = |k: &str, d: bool| args.get(k).and_then(Value::as_bool).unwrap_or(d);
                let out = match name {
                    "burrow_tree" => self.tool_tree(str_arg("id")),
                    "burrow_read_conclusion" => self.tool_conclusion(str_arg("id")),
                    "burrow_topics" => self.tool_topics(str_arg("profile")),
                    "burrow_topic" => self.tool_topic(str_arg("topic"), str_arg("profile")),
                    "burrow_sessions" => self.tool_sessions(&Filter::from_args(&args)),
                    "burrow_search" => {
                        self.tool_search(
                            str_arg("query"),
                            &Filter::from_args(&args),
                            bool_arg("full_text", true),
                        )
                        .await
                    }
                    "burrow_read_thread" => {
                        self.tool_read(
                            str_arg("id"),
                            num_arg("max_chars").unwrap_or(DEFAULT_MAX_CHARS),
                            num_arg("offset"),
                            bool_arg("tools", true),
                        )
                        .await
                    }
                    other => Err(anyhow::anyhow!("unknown tool {other}")),
                };
                Ok(match out {
                    Ok(text) => {
                        json!({ "content": [{ "type": "text", "text": text }], "isError": false })
                    }
                    Err(e) => {
                        json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
                    }
                })
            }
            m if m.starts_with("notifications/") => return None,
            other => Err((-32601, format!("method not found: {other}"))),
        };
        let id = id?; // notifications get no response
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, message)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
            }
        })
    }

    /// Serves until stdin closes.
    pub async fn run_stdio(&self) -> Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(l) = line else { break };
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        while let Some(line) = rx.recv().await {
            if line.trim().is_empty() {
                continue;
            }
            let resp = match serde_json::from_str::<Value>(&line) {
                Ok(req) => self.handle(&req).await,
                Err(e) => Some(
                    json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } }),
                ),
            };
            if let Some(r) = resp {
                let mut so = std::io::stdout().lock();
                writeln!(so, "{r}")?;
                so.flush()?;
            }
        }
        Ok(())
    }
}

/// The filters of burrow_sessions and burrow_search.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub agent: String,
    pub folder: String,
    pub topic: String,
    pub state: String,
    pub since_days: Option<i64>,
    pub limit: usize,
    pub profile: String,
}

impl Filter {
    fn from_args(args: &Value) -> Self {
        let s = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        Self {
            agent: s("agent").to_lowercase(),
            folder: s("folder"),
            topic: s("topic"),
            state: s("state").to_lowercase(),
            since_days: args
                .get("since_days")
                .and_then(Value::as_i64)
                .filter(|d| *d > 0),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(DEFAULT_LIMIT, |n| (n as usize).max(1)),
            profile: s("profile"),
        }
    }

    fn since(&self, now: i64) -> Option<i64> {
        self.since_days.map(|d| now - d * DAY_MS)
    }

    /// Whether a session (its root) passes the agent, folder, state and
    /// topic filters. `topics`: the topic ids `topic` names ("" for none).
    fn keeps(&self, root: &Thread, topics: &Option<Vec<String>>) -> bool {
        (self.agent.is_empty() || root.backend == self.agent)
            && (self.folder.is_empty() || root.cwd.contains(&self.folder))
            && (self.state.is_empty() || root.state.as_str() == self.state)
            && topics.as_ref().is_none_or(|ids| {
                ids.iter()
                    .any(|id| root.topic.as_deref().unwrap_or("") == id)
            })
    }
}

/// What a thread is about, for a list: its title, question or quote.
fn about(t: &Thread) -> &str {
    t.title
        .as_deref()
        .or(t.question.as_deref())
        .or(t.anchor.as_ref().map(|a| a.quote.as_str()))
        .unwrap_or("untitled")
}

/// Around the first place in `text` where a line holds every term, or
/// failing that the first term; `None` when `text` lacks a term.
fn snippet(text: &str, terms: &[String]) -> Option<String> {
    let lower = text.to_lowercase();
    if !terms.iter().all(|w| lower.contains(w.as_str())) {
        return None;
    }
    let line = text
        .lines()
        .find(|l| {
            let l = l.to_lowercase();
            terms.iter().all(|w| l.contains(w.as_str()))
        })
        .or_else(|| {
            text.lines()
                .find(|l| l.to_lowercase().contains(terms[0].as_str()))
        })?;
    let l = line.to_lowercase();
    // Byte offsets of the lowercased line match the line's only for ASCII;
    // count characters instead.
    let at = l
        .find(terms[0].as_str())
        .map_or(0, |b| l[..b].chars().count());
    let start = at.saturating_sub(80);
    let piece: String = line.chars().skip(start).take(240).collect();
    Some(format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        excerpt(&piece, 240),
        if line.chars().count() > start + 240 {
            "…"
        } else {
            ""
        }
    ))
}

/// A page of `text`: `max` characters from `offset`, or the last `max`.
fn page(text: &str, max: usize, offset: Option<usize>) -> String {
    let total = text.chars().count();
    let (from, to) = match offset {
        Some(o) => (o.min(total), (o.min(total) + max).min(total)),
        None => (total.saturating_sub(max), total),
    };
    if from == 0 && to == total {
        return text.to_string();
    }
    let body: String = text.chars().skip(from).take(to - from).collect();
    let mut out = format!("[characters {from}–{to} of {total}");
    if from > 0 {
        out.push_str(&format!("; earlier: offset={}", from.saturating_sub(max)));
    }
    if to < total {
        out.push_str(&format!("; next: offset={to}"));
    }
    out.push_str("]\n");
    out.push_str(&body);
    out
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// A time for the agent: the local date and how long ago.
fn when(ms: i64) -> String {
    let Some(at) = Local.timestamp_millis_opt(ms).single() else {
        return "unknown".into();
    };
    let ago = (Local::now() - at).num_minutes().max(0);
    let ago = match ago {
        0..60 => format!("{ago} min ago"),
        60..1440 => format!("{} h ago", ago / 60),
        _ => format!("{} days ago", ago / 1440),
    };
    format!("{} ({ago})", at.format("%a %-d %b %Y %H:%M"))
}

fn excerpt(s: &str, max: usize) -> String {
    burrow_adapter::tool_summary::truncate_chars(
        &s.split_whitespace().collect::<Vec<_>>().join(" "),
        max,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use burrow_protocol::StatusLine;

    fn thread(id: &str, backend: &str, topic: Option<&str>, at: i64, work: bool) -> Thread {
        let mut t: Thread = serde_json::from_value(json!({
            "id": id, "backend": backend, "session_id": format!("sess-{id}-0000"), "cwd": "/w", "tree_id": id,
            "title": format!("Title {id}"), "state": "idle",
            "created_at": at, "updated_at": at,
        }))
        .unwrap();
        t.topic = topic.map(Into::into);
        t.work = work;
        t
    }

    fn topic(id: &str, name: &str, work: bool) -> Topic {
        Topic {
            id: id.into(),
            name: name.into(),
            created_at: 0,
            named_by: None,
            work,
        }
    }

    /// A Claude Code session file saying `user` and `answer`.
    fn transcript(claude_dir: &Path, sid: &str, user: &str, answer: &str) {
        let a = ClaudeAdapter::new(ClaudeConfig {
            config_dir: Some(claude_dir.to_path_buf()),
            ..ClaudeConfig::default()
        });
        let path = a.session_path(Path::new("/w"), sid);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let rec = |kind: &str, uuid: &str, parent: Option<&str>, message: Value| {
            json!({
                "type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": sid,
                "cwd": "/w", "timestamp": "2026-12-01T10:00:00.000Z", "isSidechain": false,
                "userType": "external", "message": message,
            })
            .to_string()
        };
        let lines = [
            rec("user", "u1", None, json!({"role": "user", "content": user})),
            rec(
                "assistant",
                "a1",
                Some("u1"),
                json!({"id": "m1", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
                       "content": [{"type": "text", "text": answer}], "stop_reason": "end_turn"}),
            ),
        ];
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    /// A data dir with hobby sessions (on Claude and on Codex) and work
    /// sessions (on Codex and Copilot), every work thing named "Secret".
    fn setup() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("claude");
        let now = now_ms();
        let store = Store::open(&dir.path().join("burrow.db")).unwrap();
        // On Claude's store, so its transcript could be read: only the work
        // mark keeps it out.
        let mut work_answer = thread("w1", "claude", Some("job"), now - 1000, true);
        work_answer.last_answer_line = Some("Secret answer about payroll".into());
        for t in [
            thread("me", "claude", Some("g"), now - 3000, false),
            thread("h2", "codex", Some("g"), now - 2000, false),
            thread("loose", "claude", None, now - 4000, false),
            work_answer,
            thread("w2", "copilot", None, now - 500, true),
        ] {
            store.insert_thread(&t).unwrap();
        }
        // A branch of the work session.
        let mut b = thread("w1b", "claude", None, now - 900, true);
        b.tree_id = "w1".into();
        b.parent_id = Some("w1".into());
        b.title = Some("Secret branch".into());
        store.insert_thread(&b).unwrap();
        store.save_topic(&topic("g", "Garden", false)).unwrap();
        store
            .save_topic(&topic("job", "Secret payroll export", true))
            .unwrap();
        // Same name, other side: allowed.
        store.save_topic(&topic("g2", "Garden", true)).unwrap();
        let status = |topic: &str, by: &str, text: &str| TopicStatus {
            topic: topic.into(),
            lines: vec![StatusLine {
                text: text.into(),
                thread: "w1".into(),
            }],
            by: by.into(),
            written_at: 0,
            left_out: 0,
        };
        store
            .save_status(&status("job", "codex", "Secret brief"), "d")
            .unwrap();
        store
            .save_status(&status("g", "claude", "Beans are in"), "d")
            .unwrap();
        drop(store);
        for (id, user, answer) in [
            ("me", "Which beans?", "Plant the runner beans in May."),
            ("h2", "Trellis plan", "Bamboo trellis for the beans."),
            ("loose", "Shed roof", "Use EPDM on the shed."),
            (
                "w1",
                "Secret payroll",
                "Secret salaries table in payroll.rs",
            ),
            ("w1b", "Secret branch", "Secret more payroll"),
            ("w2", "Secret merger", "Secret merger code"),
        ] {
            transcript(&claude, &format!("sess-{id}-0000"), user, answer);
        }
        (dir, claude)
    }

    fn server(dir: &Path, claude: &Path, caller: Caller, windows: bool) -> McpServer {
        // Work sessions on Codex and Copilot read their transcripts through
        // those agents' stores, which these tests don't have: point them at
        // nothing. Hobby Codex threads fail to read the same way, which is
        // fine for what is tested.
        McpServer::with_access(
            caller,
            dir,
            Homes {
                claude_config_dir: Some(claude.to_path_buf()),
                copilot_home: Some(dir.join("none")),
                codex_home: Some(dir.join("none")),
                gemini_home: Some(dir.join("none")),
                opencode_data_dir: Some(dir.join("none")),
            },
            Access::new(None, windows),
        )
    }

    /// Every tool, every way of asking: nothing of a work session, topic
    /// or brief reaches an agent that isn't cleared for work, with work
    /// windows on or off.
    #[tokio::test]
    async fn nothing_of_work_reaches_uncleared_agents() {
        let (dir, claude) = setup();
        for windows in [false, true] {
            for caller in [
                Caller::Thread("me".into()),
                Caller::Thread("loose".into()),
                Caller::Agent {
                    backend: "claude".into(),
                    work: false,
                },
                Caller::Agent {
                    backend: "antigravity".into(),
                    work: true,
                },
                Caller::Agent {
                    backend: "opencode".into(),
                    work: false,
                },
            ] {
                let s = server(dir.path(), &claude, caller.clone(), windows);
                let mut outs: Vec<String> = Vec::new();
                let mut push = |r: Result<String>| {
                    outs.push(match r {
                        Ok(t) => t,
                        Err(e) => format!("{e:#}"),
                    })
                };
                for profile in ["", "all", "work", "hobby"] {
                    push(s.tool_topics(profile));
                    for t in ["", "none", "job", "secret", "Garden", "g2", "payroll"] {
                        push(s.tool_topic(t, profile));
                    }
                    for f in [
                        json!({}),
                        json!({"agent": "codex"}),
                        json!({"agent": "copilot"}),
                        json!({"topic": "job"}),
                        json!({"limit": 100, "since_days": 3650}),
                    ] {
                        let mut f = Filter::from_args(&f);
                        f.profile = profile.into();
                        push(s.tool_sessions(&f));
                        for q in ["secret", "payroll", "merger", "title", "w"] {
                            push(s.tool_search(q, &f, true).await);
                        }
                    }
                }
                for id in ["", "me", "w1", "w1b", "w2", "job"] {
                    push(s.tool_tree(id));
                    push(s.tool_read(id, 100_000, None, true).await);
                    push(s.tool_read(id, 10, Some(0), true).await);
                }
                // (The query is echoed, so not just "secret".)
                let marks = [
                    "salaries",
                    "merger code",
                    "more payroll",
                    "secret payroll",
                    "secret brief",
                    "secret answer",
                    "secret branch",
                    "secret merger",
                    "id=w1",
                    "id=w2",
                    "topic=job",
                    "topic=g2",
                ];
                for out in outs {
                    let low = out.to_lowercase();
                    for m in marks {
                        assert!(
                            !low.contains(m),
                            "{caller:?} windows={windows}: {m} in {out}"
                        );
                    }
                }
            }
        }
    }

    /// Codex and Copilot see everything, in hobby sessions too; with work
    /// windows on, the lists keep to their own side unless asked.
    #[tokio::test]
    async fn cleared_agents_see_both_sides() {
        let (dir, claude) = setup();
        // A hobby session on Codex.
        let s = server(dir.path(), &claude, Caller::Thread("h2".into()), true);
        let own = s.tool_topics("").unwrap();
        assert!(own.contains("* topic=g name=\"Garden\""), "{own}");
        assert!(!own.contains("Secret"), "own side by default: {own}");
        let all = s.tool_topics("all").unwrap();
        assert!(
            all.contains("Secret payroll export") && all.contains("Secret brief"),
            "{all}"
        );
        let work = s.tool_sessions(&Filter {
            profile: "work".into(),
            limit: 10,
            ..Filter::default()
        });
        let work = work.unwrap();
        assert!(work.contains("id=w1 ") && work.contains("id=w2 "), "{work}");
        assert!(!work.contains("id=me "), "{work}");
        assert!(s.tool_tree("w1").unwrap().contains("id=w1b"));
        let hits = s
            .tool_search(
                "secret",
                &Filter {
                    profile: "all".into(),
                    limit: 10,
                    ..Filter::default()
                },
                false,
            )
            .await
            .unwrap();
        assert!(
            hits.contains("id=w1 ") && hits.contains("id=w1b "),
            "{hits}"
        );
        // Without work windows: everything at once, and no profile talk.
        let s = server(dir.path(), &claude, Caller::Thread("h2".into()), false);
        let all = s.tool_topics("").unwrap();
        assert!(
            all.contains("Secret payroll export") && all.contains("Garden"),
            "{all}"
        );
        assert!(!all.contains("profile"), "{all}");
        let tools = s.tools().to_string();
        assert!(!tools.contains("\"profile\""), "{tools}");
        let tools = server(dir.path(), &claude, Caller::Thread("h2".into()), true)
            .tools()
            .to_string();
        assert!(tools.contains("\"profile\""), "{tools}");
    }

    #[tokio::test]
    async fn search_reads_the_text_and_reading_pages() {
        let (dir, claude) = setup();
        let s = server(dir.path(), &claude, Caller::Thread("me".into()), false);
        let f = Filter {
            limit: 10,
            ..Filter::default()
        };
        let hits = s.tool_search("EPDM shed", &f, true).await.unwrap();
        assert!(hits.contains("id=loose "), "{hits}");
        assert!(hits.contains("Use EPDM on the shed"), "{hits}");
        assert!(!hits.contains("id=me "), "{hits}");
        // Titles only.
        let hits = s.tool_search("epdm", &f, false).await.unwrap();
        assert!(hits.starts_with("0 threads"), "{hits}");
        let hits = s.tool_search("Title loose", &f, false).await.unwrap();
        assert!(hits.contains("id=loose "), "{hits}");
        // Filters.
        let only_g = Filter {
            topic: "garden".into(),
            limit: 10,
            ..Filter::default()
        };
        let hits = s.tool_search("beans", &only_g, true).await.unwrap();
        assert!(
            hits.contains("id=me ") && !hits.contains("id=loose"),
            "{hits}"
        );
        let listed = s.tool_sessions(&only_g).unwrap();
        assert!(
            listed.contains("* id=me ") && !listed.contains("id=loose"),
            "{listed}"
        );

        let whole = s.tool_read("loose", 100_000, None, true).await;
        let whole = whole.unwrap();
        assert!(
            whole.contains("User: Shed roof") && whole.contains("EPDM"),
            "{whole}"
        );
        let first = s.tool_read("loose", 10, Some(0), true).await.unwrap();
        assert!(first.starts_with("[characters 0–10 of "), "{first}");
        assert!(first.contains("next: offset=10"), "{first}");
        let last = s.tool_read("loose", 10, None, true).await.unwrap();
        assert!(last.contains("earlier: offset="), "{last}");
    }

    #[test]
    fn pages_and_snippets() {
        assert_eq!(page("abcdef", 10, None), "abcdef");
        assert_eq!(
            page("abcdef", 2, Some(2)),
            "[characters 2–4 of 6; earlier: offset=0; next: offset=4]\ncd"
        );
        assert_eq!(
            page("abcdef", 4, None),
            "[characters 2–6 of 6; earlier: offset=0]\ncdef"
        );
        let terms = vec!["beans".to_string(), "may".to_string()];
        assert_eq!(
            snippet("Hello\nPlant the Beans in May.\n", &terms).as_deref(),
            Some("Plant the Beans in May.")
        );
        assert_eq!(snippet("beans only", &terms), None);
    }
}
