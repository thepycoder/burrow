//! SQLite store (SPEC §4). Holds only the tree: threads, anchors, colours,
//! read state, settings. Transcript content stays in the backend's own store.

use std::path::{Path, PathBuf};

use anyhow::Result;
use burrow_adapter::SessionSummary;
use burrow_adapter::claude::{CachedSummary, SummaryChanges};
use burrow_protocol::{
    Anchor, Thread, ThreadGist, ThreadState, TitleSource, Topic, TopicStatus, backends,
};
use rusqlite::{Connection, OptionalExtension, params};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS thread (
  id            TEXT PRIMARY KEY,
  backend       TEXT NOT NULL,
  session_id    TEXT NOT NULL,
  cwd           TEXT NOT NULL,
  tree_id       TEXT NOT NULL,
  parent_id     TEXT REFERENCES thread(id),
  title         TEXT,
  color         TEXT,
  state         TEXT NOT NULL,
  unread        INTEGER NOT NULL DEFAULT 0,
  model         TEXT, effort TEXT, permission_mode TEXT,
  imported      INTEGER NOT NULL DEFAULT 0,
  created_at    INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  ultracode     INTEGER NOT NULL DEFAULT 0,
  archived      INTEGER NOT NULL DEFAULT 0,
  todo          INTEGER NOT NULL DEFAULT 0,
  title_source  TEXT,                 -- NULL/'derived' | 'generated' | 'user'
  topic_id      TEXT,                 -- roots only; NULL: loose
  topic_set     INTEGER NOT NULL DEFAULT 0, -- the user chose topic_id
  visited_at    INTEGER NOT NULL DEFAULT 0, -- last opened or written in by the user
  work          INTEGER NOT NULL DEFAULT 0  -- a work session (docs/PROFILES.md)
);
CREATE INDEX IF NOT EXISTS thread_session ON thread(backend, session_id);
CREATE INDEX IF NOT EXISTS thread_tree ON thread(tree_id);

-- fork_at_uuid is NULL while a fork waits for its parent's turn to finish
-- (deviation from SPEC §4, which has it NOT NULL).
CREATE TABLE IF NOT EXISTS anchor (
  child_id          TEXT PRIMARY KEY REFERENCES thread(id),
  parent_id         TEXT NOT NULL REFERENCES thread(id),
  message_uuid      TEXT NOT NULL,
  fork_at_uuid      TEXT,
  start_offset      INTEGER NOT NULL,
  end_offset        INTEGER NOT NULL,
  quote             TEXT NOT NULL,
  prefix            TEXT NOT NULL,
  suffix            TEXT NOT NULL,
  checkpoint        INTEGER NOT NULL DEFAULT 0,
  handover          INTEGER NOT NULL DEFAULT 0  -- continued on another agent
);
-- one_passage_per_thread (partial, checkpoints excluded) is created by
-- `migrate`, after older databases gained the `checkpoint` column.

CREATE TABLE IF NOT EXISTS topic (
  id            TEXT PRIMARY KEY,
  name          TEXT NOT NULL COLLATE NOCASE,
  created_at    INTEGER NOT NULL,
  named_by      TEXT,                 -- the backend that made it; NULL: the user
  work          INTEGER NOT NULL DEFAULT 0, -- holds work sessions only
  UNIQUE (name, work)
);

CREATE TABLE IF NOT EXISTS topic_status (
  topic_id      TEXT PRIMARY KEY,
  status        TEXT NOT NULL,        -- JSON: burrow_protocol::TopicStatus
  digest        TEXT NOT NULL         -- of the text it was written from
);

-- A thread's gist (docs/CANVAS.md).
CREATE TABLE IF NOT EXISTS thread_gist (
  thread_id     TEXT PRIMARY KEY,
  gist          TEXT NOT NULL,
  written_at    INTEGER NOT NULL,
  digest        TEXT NOT NULL         -- of the text it was written from
);

-- Whether a thread waits on the user (docs/WAITING.md): one row per
-- verdict, never deleted, to train a better judge on later. `input` is
-- what the model judged; `dismissed_at` when the user said it was done.
CREATE TABLE IF NOT EXISTS thread_waiting (
  thread_id     TEXT NOT NULL,
  digest        TEXT NOT NULL,        -- of `input`
  input         TEXT NOT NULL,
  waits         INTEGER NOT NULL,     -- the model's verdict
  reason        TEXT NOT NULL,        -- what for; '' when done
  judged_by     TEXT NOT NULL,        -- the backend asked
  judged_at     INTEGER NOT NULL,
  dismissed_at  INTEGER,              -- NULL: the user hasn't overruled it
  PRIMARY KEY (thread_id, digest)
);

CREATE TABLE IF NOT EXISTS setting (key TEXT PRIMARY KEY, value TEXT NOT NULL);

-- Claude Code's session list summaries, kept across restarts so unchanged
-- session files aren't read again (burrow_adapter::claude::CachedSummary).
-- A row is used only while its file has the same ino, size and mtime_ns
-- (dev is kept, not compared: it can change across a reboot). u64 values
-- are stored as their i64 bit pattern.
CREATE TABLE IF NOT EXISTS session_summary (
  path          TEXT PRIMARY KEY,
  dev           INTEGER NOT NULL,
  ino           INTEGER NOT NULL,
  size          INTEGER NOT NULL,
  mtime_ns      INTEGER NOT NULL,
  session_id    TEXT NOT NULL,
  cwd           TEXT NOT NULL,
  title         TEXT NOT NULL,
  updated_at    INTEGER NOT NULL,
  message_count INTEGER NOT NULL
);

-- The navigators' graphs, logs, scopes and days (docs/NAVIGATOR.md): one
-- JSON document per side (work = 1), kept by crate::navigator.
CREATE TABLE IF NOT EXISTS navigator (work INTEGER PRIMARY KEY, doc TEXT NOT NULL);

-- The daemon's own bookkeeping (not user settings): summary_format.
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
"#;

pub struct Store {
    conn: Connection,
}

fn row_to_thread(r: &rusqlite::Row) -> rusqlite::Result<Thread> {
    let state: String = r.get("state")?;
    Ok(Thread {
        id: r.get("id")?,
        backend: r.get("backend")?,
        session_id: r.get("session_id")?,
        cwd: r.get("cwd")?,
        tree_id: r.get("tree_id")?,
        parent_id: r.get("parent_id")?,
        title: r.get("title")?,
        title_source: r
            .get::<_, Option<String>>("title_source")
            .ok()
            .flatten()
            .map(|s| TitleSource::parse(&s))
            .unwrap_or_default(),
        color: r.get("color")?,
        state: ThreadState::parse(&state).unwrap_or(ThreadState::Idle),
        unread: r.get::<_, i64>("unread")? != 0,
        model: r.get("model")?,
        effort: r.get("effort")?,
        permission_mode: r.get("permission_mode")?,
        imported: r.get::<_, i64>("imported")? != 0,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        anchor: None,
        question: None,
        last_answer_line: None,
        pending: None,
        error: None,
        // Absent in a database a newer burrowd hasn't migrated yet.
        ultracode: r.get::<_, i64>("ultracode").unwrap_or(0) != 0,
        archived: r.get::<_, i64>("archived").unwrap_or(0) != 0,
        todo: r.get::<_, i64>("todo").unwrap_or(0) != 0,
        visited_at: r.get("visited_at").unwrap_or(0),
        topic: r.get("topic_id").unwrap_or(None),
        topic_set: r.get::<_, i64>("topic_set").unwrap_or(0) != 0,
        queued: Vec::new(),
        // Columns added by `migrate` (docs/CONCLUSIONS.md).
        marked: r.get::<_, i64>("marked").unwrap_or(0) != 0,
        main_branch: r.get("main_branch").unwrap_or(None),
        conclusion: r
            .get::<_, Option<String>>("conclusion")
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok()),
        concluding: None,
        conclusion_sent: r.get("conclusion_sent").unwrap_or(None),
        waiting: None,
        steerable: false,
        tasks: Vec::new(),
        workspace: None,
        plan: Vec::new(),
        context: None,
        efforts: Vec::new(),
        work: match r.get::<_, i64>("work") {
            Ok(w) => w != 0,
            // A database not migrated yet: the old rule, by the agent.
            Err(_) => backends::WORK.contains(&r.get::<_, String>("backend")?.as_str()),
        },
    })
}

fn row_to_anchor(r: &rusqlite::Row) -> rusqlite::Result<(String, Anchor)> {
    Ok((
        r.get("child_id")?,
        Anchor {
            parent_id: r.get("parent_id")?,
            message_uuid: r.get("message_uuid")?,
            fork_at_uuid: r.get("fork_at_uuid")?,
            start: r.get::<_, i64>("start_offset")? as usize,
            end: r.get::<_, i64>("end_offset")? as usize,
            quote: r.get("quote")?,
            prefix: r.get("prefix")?,
            suffix: r.get("suffix")?,
            // Absent in a database a newer burrowd hasn't migrated yet.
            checkpoint: r.get::<_, i64>("checkpoint").unwrap_or(0) != 0,
            handover: r.get::<_, i64>("handover").unwrap_or(0) != 0,
        },
    ))
}

fn row_to_summary(r: &rusqlite::Row) -> rusqlite::Result<CachedSummary> {
    let path = PathBuf::from(r.get::<_, String>("path")?);
    Ok(CachedSummary {
        dev: r.get::<_, i64>("dev")? as u64,
        ino: r.get::<_, i64>("ino")? as u64,
        size: r.get::<_, i64>("size")? as u64,
        mtime_ns: r.get("mtime_ns")?,
        summary: SessionSummary {
            session_id: r.get("session_id")?,
            cwd: r.get("cwd")?,
            title: r.get("title")?,
            updated_at: r.get("updated_at")?,
            message_count: r.get::<_, i64>("message_count")? as u32,
            path: path.clone(),
        },
        path,
    })
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    Ok(conn
        .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?
        .exists(params![table, column])?)
}

/// Brings an existing database up to the current schema. Idempotent.
fn migrate(conn: &Connection) -> Result<()> {
    if !has_column(conn, "anchor", "checkpoint")? {
        conn.execute_batch("ALTER TABLE anchor ADD COLUMN checkpoint INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !has_column(conn, "anchor", "handover")? {
        conn.execute_batch("ALTER TABLE anchor ADD COLUMN handover INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !has_column(conn, "thread", "ultracode")? {
        conn.execute_batch("ALTER TABLE thread ADD COLUMN ultracode INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !has_column(conn, "thread", "archived")? {
        conn.execute_batch("ALTER TABLE thread ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !has_column(conn, "thread", "todo")? {
        conn.execute_batch("ALTER TABLE thread ADD COLUMN todo INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !has_column(conn, "thread", "title_source")? {
        conn.execute_batch("ALTER TABLE thread ADD COLUMN title_source TEXT;")?;
    }
    if !has_column(conn, "topic", "named_by")? {
        conn.execute_batch("ALTER TABLE topic ADD COLUMN named_by TEXT;")?;
    }
    if !has_column(conn, "thread", "topic_id")? {
        conn.execute_batch(
            "ALTER TABLE thread ADD COLUMN topic_id TEXT;
             ALTER TABLE thread ADD COLUMN topic_set INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !has_column(conn, "thread", "visited_at")? {
        // Not known for what was there already: threads that ran a turn here
        // (they have a colour) start from their last message.
        conn.execute_batch(
            "ALTER TABLE thread ADD COLUMN visited_at INTEGER NOT NULL DEFAULT 0;
             UPDATE thread SET visited_at = updated_at WHERE color IS NOT NULL;",
        )?;
    }
    if !has_column(conn, "thread", "work")? {
        // Profiles (docs/PROFILES.md): sessions split as before, by agent.
        // A topic is work when an agent cleared for work named it or it
        // holds only work sessions; sessions filed under a topic of the
        // other side are loose again, and refiled. A brief such an agent
        // wrote of a topic that is now hobby goes (it is written again).
        let work = backends::WORK
            .iter()
            .map(|b| format!("'{b}'"))
            .collect::<Vec<_>>()
            .join(", ");
        conn.execute_batch(&format!(
            "BEGIN;
             ALTER TABLE thread ADD COLUMN work INTEGER NOT NULL DEFAULT 0;
             UPDATE thread SET work = 1 WHERE backend IN ({work});
             CREATE TABLE topic_v2 (
               id TEXT PRIMARY KEY, name TEXT NOT NULL COLLATE NOCASE,
               created_at INTEGER NOT NULL, named_by TEXT,
               work INTEGER NOT NULL DEFAULT 0, UNIQUE (name, work));
             INSERT INTO topic_v2 (id, name, created_at, named_by, work)
               SELECT id, name, created_at, named_by,
                 CASE WHEN named_by IN ({work}) THEN 1
                      WHEN EXISTS (SELECT 1 FROM thread t WHERE t.topic_id = topic.id)
                       AND NOT EXISTS (SELECT 1 FROM thread t
                                       WHERE t.topic_id = topic.id AND t.work = 0) THEN 1
                      ELSE 0 END
               FROM topic;
             DROP TABLE topic;
             ALTER TABLE topic_v2 RENAME TO topic;
             UPDATE thread SET topic_id = NULL, topic_set = 0
               WHERE topic_id IS NOT NULL
                 AND work != (SELECT work FROM topic WHERE topic.id = thread.topic_id);
             DELETE FROM topic_status
               WHERE topic_id NOT IN (SELECT id FROM topic WHERE work = 1)
                 AND json_extract(status, '$.by') IN ({work});
             COMMIT;"
        ))?;
    }
    if !has_column(conn, "thread", "marked")? {
        // Marked branches and their conclusions (docs/CONCLUSIONS.md).
        conn.execute_batch(
            "ALTER TABLE thread ADD COLUMN marked INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE thread ADD COLUMN conclusion TEXT;  -- JSON: proto::Conclusion
             ALTER TABLE thread ADD COLUMN conclusion_sent TEXT;",
        )?;
    }
    if !has_column(conn, "thread", "main_branch")? {
        // The branch a thread's main line goes on in (SPEC §6.2d).
        conn.execute_batch("ALTER TABLE thread ADD COLUMN main_branch TEXT;")?;
    }
    // One thread per passage (D11), but any number of checkpoints per turn.
    conn.execute_batch(
        "DROP INDEX IF EXISTS one_thread_per_passage;
         CREATE UNIQUE INDEX IF NOT EXISTS one_thread_per_passage_v2
           ON anchor(parent_id, message_uuid, start_offset, end_offset) WHERE checkpoint = 0;",
    )?;
    Ok(())
}

fn insert_thread(conn: &Connection, t: &Thread) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO thread (id, backend, session_id, cwd, tree_id, parent_id, title, color, state, unread,
                             model, effort, permission_mode, imported, created_at, updated_at, ultracode,
                             archived, todo, title_source, topic_id, topic_set, visited_at, work,
                             marked, conclusion, conclusion_sent, main_branch)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28)",
    )?
    .execute(params![
            t.id,
            t.backend,
            t.session_id,
            t.cwd,
            t.tree_id,
            t.parent_id,
            t.title,
            t.color,
            t.state.as_str(),
            t.unread as i64,
            t.model,
            t.effort,
            t.permission_mode,
            t.imported as i64,
            t.created_at,
            t.updated_at,
            t.ultracode as i64,
            t.archived as i64,
            t.todo as i64,
            t.title_source.as_str(),
            t.topic,
            t.topic_set as i64,
            t.visited_at,
            t.work as i64,
            t.marked as i64,
            conclusion_json(t),
            t.conclusion_sent,
            t.main_branch
        ],
    )?;
    Ok(())
}

fn update_thread(conn: &Connection, t: &Thread) -> Result<()> {
    conn.prepare_cached(
        "UPDATE thread SET session_id = ?2, title = ?3, color = ?4, state = ?5, unread = ?6,
                           model = ?7, effort = ?8, permission_mode = ?9, updated_at = ?10,
                           ultracode = ?11, archived = ?12, todo = ?13, title_source = ?14,
                           topic_id = ?15, topic_set = ?16, visited_at = ?17, work = ?18,
                           marked = ?19, conclusion = ?20, conclusion_sent = ?21,
                           main_branch = ?22
         WHERE id = ?1",
    )?
    .execute(params![
        t.id,
        t.session_id,
        t.title,
        t.color,
        t.state.as_str(),
        t.unread as i64,
        t.model,
        t.effort,
        t.permission_mode,
        t.updated_at,
        t.ultracode as i64,
        t.archived as i64,
        t.todo as i64,
        t.title_source.as_str(),
        t.topic,
        t.topic_set as i64,
        t.visited_at,
        t.work as i64,
        t.marked as i64,
        conclusion_json(t),
        t.conclusion_sent,
        t.main_branch
    ])?;
    Ok(())
}

fn conclusion_json(t: &Thread) -> Option<String> {
    t.conclusion
        .as_ref()
        .and_then(|c| serde_json::to_string(c).ok())
}

/// `settings` with the folder new sessions start in filled in
/// (`DEFAULT_FOLDER`).
fn with_default_folder(mut all: Vec<(String, String)>) -> Vec<(String, String)> {
    if let Some((_, v)) = all
        .iter_mut()
        .find(|(k, v)| k == burrow_protocol::settings::DEFAULT_FOLDER && v.trim().is_empty())
        && let Some(home) = dirs::home_dir()
    {
        let projects = home.join("Projects");
        let dir = if projects.is_dir() { projects } else { home };
        *v = dir.display().to_string();
    }
    all
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // With WAL, NORMAL syncs at checkpoints instead of at every commit:
        // a power cut may lose the last commits (colours, read state; the
        // mirror re-derives its rows) but never corrupts the database.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Self { conn })
    }

    /// Read-only handle (for the MCP server, which runs while burrowd writes).
    pub fn open_readonly(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Self { conn })
    }

    pub fn insert_thread(&self, t: &Thread) -> Result<()> {
        insert_thread(&self.conn, t)
    }

    /// Persists the mutable columns of a thread.
    pub fn update_thread(&self, t: &Thread) -> Result<()> {
        update_thread(&self.conn, t)
    }

    /// Inserts `new` threads and updates `changed` ones in one transaction,
    /// so a mirror sync costs one commit rather than one per thread.
    pub fn save_threads(&mut self, new: &[Thread], changed: &[Thread]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for t in new {
            insert_thread(&tx, t)?;
        }
        for t in changed {
            update_thread(&tx, t)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_anchor(&self, child_id: &str, a: &Anchor) -> Result<()> {
        self.conn.execute(
            "INSERT INTO anchor (child_id, parent_id, message_uuid, fork_at_uuid, start_offset, end_offset, quote, prefix, suffix, checkpoint, handover)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                child_id,
                a.parent_id,
                a.message_uuid,
                a.fork_at_uuid,
                a.start as i64,
                a.end as i64,
                a.quote,
                a.prefix,
                a.suffix,
                a.checkpoint as i64,
                a.handover as i64
            ],
        )?;
        Ok(())
    }

    /// Records where a fork that waited for its parent's turn starts: at
    /// `fork_at`, anchored in `message_uuid` (picked only then for a
    /// checkpoint at the end of the latest turn).
    pub fn set_fork_point(&self, child_id: &str, message_uuid: &str, fork_at: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE anchor SET message_uuid = ?2, fork_at_uuid = ?3 WHERE child_id = ?1",
            params![child_id, message_uuid, fork_at],
        )?;
        Ok(())
    }

    /// All threads with their anchors attached.
    pub fn load_threads(&self) -> Result<Vec<Thread>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM thread ORDER BY created_at, id")?;
        let mut threads: Vec<Thread> = stmt
            .query_map([], row_to_thread)?
            .collect::<rusqlite::Result<_>>()?;
        let mut stmt = self.conn.prepare("SELECT * FROM anchor")?;
        let anchors: Vec<(String, Anchor)> = stmt
            .query_map([], row_to_anchor)?
            .collect::<rusqlite::Result<_>>()?;
        for (child, a) in anchors {
            if let Some(t) = threads.iter_mut().find(|t| t.id == child) {
                t.anchor = Some(a);
            }
        }
        Ok(threads)
    }

    pub fn find_by_session(&self, backend: &str, session_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM thread WHERE backend = ?1 AND session_id = ?2 ORDER BY created_at LIMIT 1",
                params![backend, session_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Oldest first.
    pub fn topics(&self) -> Result<Vec<Topic>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM topic ORDER BY created_at, id")?;
        let rows = stmt.query_map([], |r| {
            let named_by: Option<String> = r.get("named_by")?;
            Ok(Topic {
                work: match r.get::<_, i64>("work") {
                    Ok(w) => w != 0,
                    // Not migrated yet: the old rule.
                    Err(_) => named_by
                        .as_deref()
                        .is_some_and(|b| backends::WORK.contains(&b)),
                },
                id: r.get("id")?,
                name: r.get("name")?,
                created_at: r.get("created_at")?,
                named_by,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds the topic, or renames it if it is there.
    pub fn save_topic(&self, t: &Topic) -> Result<()> {
        self.conn.execute(
            "INSERT INTO topic (id, name, created_at, named_by, work) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, named_by = excluded.named_by,
                                           work = excluded.work",
            params![t.id, t.name, t.created_at, t.named_by, t.work as i64],
        )?;
        Ok(())
    }

    pub fn delete_topic(&self, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM topic WHERE id = ?1", [id])?;
        self.conn
            .execute("DELETE FROM topic_status WHERE topic_id = ?1", [id])?;
        Ok(())
    }

    /// The topics' statuses, each with the digest of what it was written
    /// from. One that can't be read is left out (it gets written again).
    pub fn statuses(&self) -> Result<Vec<(TopicStatus, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT status, digest FROM topic_status ORDER BY topic_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (json, digest) = row?;
            if let Ok(s) = serde_json::from_str(&json) {
                out.push((s, digest));
            }
        }
        Ok(out)
    }

    pub fn save_status(&self, s: &TopicStatus, digest: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO topic_status (topic_id, status, digest) VALUES (?1, ?2, ?3)",
            params![s.topic, serde_json::to_string(s)?, digest],
        )?;
        Ok(())
    }

    /// The threads' gists, each with the digest of what it was written from.
    pub fn gists(&self) -> Result<Vec<(ThreadGist, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT thread_id, gist, written_at, digest FROM thread_gist")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                ThreadGist {
                    thread: r.get(0)?,
                    text: r.get(1)?,
                    written_at: r.get(2)?,
                },
                r.get(3)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_gist(&self, g: &ThreadGist, digest: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO thread_gist (thread_id, gist, written_at, digest) VALUES (?1, ?2, ?3, ?4)",
            params![g.thread, g.text, g.written_at, digest],
        )?;
        Ok(())
    }

    /// Each thread's latest verdict: (thread, digest, what it waits for —
    /// `None` when done or dismissed).
    pub fn waiting(&self) -> Result<Vec<(String, String, Option<String>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, digest, waits, reason, dismissed_at FROM thread_waiting w
             WHERE judged_at = (SELECT MAX(judged_at) FROM thread_waiting
                                WHERE thread_id = w.thread_id)",
        )?;
        let rows = stmt.query_map([], |r| {
            let waits = r.get::<_, i64>(2)? != 0 && r.get::<_, Option<i64>>(4)?.is_none();
            Ok((r.get(0)?, r.get(1)?, waits.then(|| r.get(3)).transpose()?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A verdict on `input`; judged again, the new one replaces it but
    /// the user's dismissal stays.
    #[allow(clippy::too_many_arguments)]
    pub fn save_waiting(
        &self,
        thread: &str,
        digest: &str,
        input: &str,
        reason: Option<&str>,
        judged_by: &str,
        judged_at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO thread_waiting
               (thread_id, digest, input, waits, reason, judged_by, judged_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (thread_id, digest) DO UPDATE SET
               waits = ?4, reason = ?5, judged_by = ?6, judged_at = ?7",
            params![
                thread,
                digest,
                input,
                reason.is_some() as i64,
                reason.unwrap_or_default(),
                judged_by,
                judged_at
            ],
        )?;
        Ok(())
    }

    /// The user says the verdict on `digest` is wrong: it's done.
    pub fn dismiss_waiting(&self, thread: &str, digest: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE thread_waiting SET dismissed_at = ?3 WHERE thread_id = ?1 AND digest = ?2",
            params![thread, digest, at],
        )?;
        Ok(())
    }

    /// Whether something that happens once has ([`Self::set_done`]).
    pub fn is_done(&self, key: &str) -> Result<bool> {
        let n: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM meta WHERE key = ?1", [key], |r| {
                    r.get(0)
                })?;
        Ok(n > 0)
    }

    pub fn set_done(&self, key: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, 1)",
            [key],
        )?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM setting WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// A navigator's document (docs/NAVIGATOR.md), if it has one.
    pub fn navigator(&self, work: bool) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT doc FROM navigator WHERE work = ?1",
                [work as i64],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn save_navigator(&self, work: bool, doc: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO navigator (work, doc) VALUES (?1, ?2)
             ON CONFLICT(work) DO UPDATE SET doc = excluded.doc",
            params![work as i64, doc],
        )?;
        Ok(())
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Defaults overlaid with stored values, in default order then extras.
    pub fn settings(&self) -> Result<Vec<(String, String)>> {
        let mut out: Vec<(String, String)> = burrow_protocol::settings::defaults()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM setting ORDER BY key")?;
        let stored: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (k, v) in stored {
            match out.iter_mut().find(|(ok, _)| *ok == k) {
                Some(slot) => slot.1 = v,
                None => out.push((k, v)),
            }
        }
        burrow_protocol::settings::normalize(&mut out);
        Ok(with_default_folder(out))
    }

    /// The session summaries stored by earlier runs, to seed the adapter
    /// with. When they were stored under another `format`
    /// (`burrow_adapter::claude::SUMMARY_FORMAT`) they are deleted instead,
    /// and none are returned.
    pub fn load_summaries(&mut self, format: u32) -> Result<Vec<CachedSummary>> {
        let tx = self.conn.transaction()?;
        let stored: Option<i64> = tx
            .query_row(
                "SELECT value FROM meta WHERE key = 'summary_format'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if stored != Some(i64::from(format)) {
            tx.execute("DELETE FROM session_summary", [])?;
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('summary_format', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [i64::from(format)],
            )?;
            tx.commit()?;
            return Ok(Vec::new());
        }
        let rows = tx
            .prepare("SELECT * FROM session_summary")?
            .query_map([], row_to_summary)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Applies what changed in the adapter's summary cache, in one
    /// transaction: `changed` rows are written, `removed` ones deleted.
    ///
    /// Paths that aren't UTF-8 are left out (the column is TEXT): such a
    /// session is just read again at the next start. Claude Code names
    /// project dirs and session files in ASCII, so only an unusual config
    /// dir can lead there.
    pub fn apply_summary_changes(&mut self, changes: &SummaryChanges) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut upsert = tx.prepare_cached(
                "INSERT OR REPLACE INTO session_summary
                   (path, dev, ino, size, mtime_ns, session_id, cwd, title, updated_at, message_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for c in &changes.changed {
                let Some(path) = c.path.to_str() else {
                    continue;
                };
                let s = &c.summary;
                upsert.execute(params![
                    path,
                    c.dev as i64,
                    c.ino as i64,
                    c.size as i64,
                    c.mtime_ns,
                    s.session_id,
                    s.cwd,
                    s.title,
                    s.updated_at,
                    i64::from(s.message_count)
                ])?;
            }
            let mut delete = tx.prepare_cached("DELETE FROM session_summary WHERE path = ?1")?;
            for path in changes.removed.iter().filter_map(|p| p.to_str()) {
                delete.execute([path])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, parent: Option<&str>) -> Thread {
        Thread {
            id: id.into(),
            backend: "claude".into(),
            session_id: format!("s-{id}"),
            cwd: "/w".into(),
            tree_id: parent.map(|_| "root").unwrap_or(id).into(),
            parent_id: parent.map(Into::into),
            title: Some("t".into()),
            title_source: Default::default(),
            color: None,
            state: ThreadState::Running,
            unread: false,
            model: None,
            effort: None,
            permission_mode: Some("auto".into()),
            imported: false,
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

    fn anchor(start: usize, end: usize) -> Anchor {
        Anchor {
            parent_id: "root".into(),
            message_uuid: "m1".into(),
            fork_at_uuid: None,
            start,
            end,
            quote: "q".into(),
            prefix: String::new(),
            suffix: String::new(),
            checkpoint: false,
            handover: false,
        }
    }

    fn checkpoint() -> Anchor {
        Anchor {
            start: 0,
            end: 0,
            quote: String::new(),
            checkpoint: true,
            handover: false,
            ..anchor(0, 0)
        }
    }

    /// A database from before profiles: Copilot and Codex sessions become
    /// work, with their topics; a topic holding both sides keeps the hobby
    /// ones, and a brief a work agent wrote of a hobby topic goes.
    #[test]
    fn profiles_split_an_old_database_by_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("burrow.db");
        let old = SCHEMA
            .replace(
                "visited_at    INTEGER NOT NULL DEFAULT 0, -- last opened or written in by the user\n  work          INTEGER NOT NULL DEFAULT 0  -- a work session (docs/PROFILES.md)",
                "visited_at    INTEGER NOT NULL DEFAULT 0",
            )
            .replace(
                "name          TEXT NOT NULL COLLATE NOCASE,",
                "name          TEXT NOT NULL UNIQUE COLLATE NOCASE,",
            )
            .replace(
                "named_by      TEXT,                 -- the backend that made it; NULL: the user\n  work          INTEGER NOT NULL DEFAULT 0, -- holds work sessions only\n  UNIQUE (name, work)",
                "named_by      TEXT",
            );
        assert!(!old.contains(" work "), "{old}");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&old).unwrap();
            let row = |id: &str, backend: &str, topic: &str| {
                conn.execute(
                    "INSERT INTO thread (id, backend, session_id, cwd, tree_id, state, created_at, updated_at, topic_id)
                     VALUES (?1, ?2, ?1, '/w', ?1, 'idle', 1, 1, ?3)",
                    params![id, backend, topic],
                )
                .unwrap();
            };
            row("c1", "claude", "mixed");
            row("w1", "copilot", "mixed");
            row("w2", "codex", "job");
            row("c2", "claude", "named");
            for (id, name, by) in [
                ("mixed", "Garden", None),
                ("job", "Payroll", None),
                ("named", "Named by codex", Some("codex")),
            ] {
                conn.execute(
                    "INSERT INTO topic (id, name, created_at, named_by) VALUES (?1, ?2, 0, ?3)",
                    params![id, name, by],
                )
                .unwrap();
            }
            for (topic, by) in [("mixed", "copilot"), ("job", "codex"), ("named", "claude")] {
                conn.execute(
                    "INSERT INTO topic_status (topic_id, status, digest) VALUES (?1, ?2, 'd')",
                    params![
                        topic,
                        format!(r#"{{"topic":"{topic}","lines":[],"by":"{by}","written_at":0}}"#)
                    ],
                )
                .unwrap();
            }
        }
        let store = Store::open(&path).unwrap();
        let threads = store.load_threads().unwrap();
        let t = |id: &str| threads.iter().find(|t| t.id == id).unwrap();
        assert!(!t("c1").work && t("w1").work && t("w2").work && !t("c2").work);
        assert_eq!(t("c1").topic.as_deref(), Some("mixed"));
        assert_eq!(t("w1").topic, None, "out of the hobby topic");
        assert_eq!(t("w2").topic.as_deref(), Some("job"));
        assert_eq!(t("c2").topic, None, "out of the work topic");
        let topics = store.topics().unwrap();
        let side = |id: &str| topics.iter().find(|t| t.id == id).unwrap().work;
        assert!(!side("mixed") && side("job") && side("named"));
        let briefs: Vec<String> = store
            .statuses()
            .unwrap()
            .into_iter()
            .map(|(s, _)| s.topic)
            .collect();
        assert_eq!(briefs, ["job", "named"]);
        // Names are unique per side now.
        store
            .save_topic(&Topic {
                id: "g2".into(),
                name: "garden".into(),
                created_at: 0,
                named_by: None,
                work: true,
            })
            .unwrap();
        // And it opens again without migrating twice.
        drop(store);
        Store::open(&path).unwrap();
    }

    #[test]
    fn topic_profile_moves_survive_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("burrow.db");
        let mut topic = Topic {
            id: "one".into(),
            name: "Project".into(),
            created_at: 0,
            named_by: None,
            work: false,
        };
        let mut store = Store::open(&path).unwrap();
        store.save_topic(&topic).unwrap();
        for work in [true, false] {
            topic.work = work;
            store.save_topic(&topic).unwrap();
            drop(store);
            store = Store::open(&path).unwrap();
            let topics = store.topics().unwrap();
            assert_eq!(topics.len(), 1);
            assert_eq!(topics[0].work, work);
        }
    }

    #[test]
    fn roundtrip() {
        let s = Store::open_in_memory().unwrap();
        s.insert_thread(&thread("root", None)).unwrap();
        s.insert_thread(&thread("c1", Some("root"))).unwrap();
        s.insert_anchor("c1", &anchor(0, 5)).unwrap();
        s.set_fork_point("c1", "m1", "f1").unwrap();
        let mut root = thread("root", None);
        root.color = Some("red".into());
        root.state = ThreadState::Idle;
        root.unread = true;
        root.ultracode = true;
        root.archived = true;
        root.todo = true;
        root.visited_at = 7;
        s.update_thread(&root).unwrap();
        let all = s.load_threads().unwrap();
        assert_eq!(all.len(), 2);
        let get = |id: &str| all.iter().find(|t| t.id == id).unwrap();
        assert_eq!(get("root").color.as_deref(), Some("red"));
        assert!(get("root").unread);
        assert!(get("root").ultracode && !get("c1").ultracode);
        assert!(get("root").archived && !get("c1").archived);
        assert!(get("root").todo && !get("c1").todo);
        assert_eq!((get("root").visited_at, get("c1").visited_at), (7, 0));
        assert_eq!(
            get("c1").anchor.as_ref().unwrap().fork_at_uuid.as_deref(),
            Some("f1")
        );
        assert_eq!(
            s.find_by_session("claude", "s-c1").unwrap().as_deref(),
            Some("c1")
        );
        // one thread per passage
        s.insert_thread(&thread("c2", Some("root"))).unwrap();
        assert!(s.insert_anchor("c2", &anchor(0, 5)).is_err());
        // ...but any number of checkpoints at one fork point
        s.insert_anchor("c2", &checkpoint()).unwrap();
        s.insert_thread(&thread("c3", Some("root"))).unwrap();
        s.insert_anchor("c3", &checkpoint()).unwrap();
        // One at the end of a turn that is still running: its message is
        // picked when the turn ends.
        s.insert_thread(&thread("c4", Some("root"))).unwrap();
        let waiting = Anchor {
            message_uuid: String::new(),
            ..checkpoint()
        };
        s.insert_anchor("c4", &waiting).unwrap();
        s.set_fork_point("c4", "m2", "f2").unwrap();
        let all = s.load_threads().unwrap();
        assert!(
            all.iter()
                .filter(|t| t.anchor.as_ref().is_some_and(|a| a.checkpoint))
                .count()
                == 3
        );
        let c4 = all.iter().find(|t| t.id == "c4").unwrap();
        let a = c4.anchor.as_ref().unwrap();
        assert_eq!(
            (a.message_uuid.as_str(), a.fork_at_uuid.as_deref()),
            ("m2", Some("f2"))
        );
    }

    #[test]
    fn migrates_old_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE thread (id TEXT PRIMARY KEY, backend TEXT NOT NULL,
                   session_id TEXT NOT NULL, cwd TEXT NOT NULL, tree_id TEXT NOT NULL,
                   parent_id TEXT REFERENCES thread(id), title TEXT, color TEXT,
                   state TEXT NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                   model TEXT, effort TEXT, permission_mode TEXT,
                   imported INTEGER NOT NULL DEFAULT 0,
                   created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                 INSERT INTO thread (id, backend, session_id, cwd, tree_id, state, created_at, updated_at)
                   VALUES ('old', 'claude', 's-old', '/w', 'old', 'idle', 1, 1);
                 INSERT INTO thread (id, backend, session_id, cwd, tree_id, state, color, created_at, updated_at)
                   VALUES ('ran', 'claude', 's-ran', '/w', 'ran', 'idle', 'red', 1, 5);
                 CREATE TABLE anchor (child_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL,
                   message_uuid TEXT NOT NULL, fork_at_uuid TEXT, start_offset INTEGER NOT NULL,
                   end_offset INTEGER NOT NULL, quote TEXT NOT NULL, prefix TEXT NOT NULL,
                   suffix TEXT NOT NULL);
                 CREATE UNIQUE INDEX one_thread_per_passage
                   ON anchor(parent_id, message_uuid, start_offset, end_offset);",
            )
            .unwrap();
        }
        let mut s = Store::open(&path).unwrap();
        // The summary cache table is added too.
        assert!(s.load_summaries(1).unwrap().is_empty());
        let summary = cached("/p/x/a.jsonl", 1);
        s.apply_summary_changes(&SummaryChanges {
            changed: vec![summary.clone()],
            removed: vec![],
        })
        .unwrap();
        s.insert_thread(&thread("root", None)).unwrap();
        for c in ["c1", "c2"] {
            s.insert_thread(&thread(c, Some("root"))).unwrap();
            s.insert_anchor(c, &checkpoint()).unwrap();
        }
        let mut uc = thread("uc", None);
        uc.ultracode = true;
        uc.archived = true;
        s.insert_thread(&uc).unwrap();
        drop(s);
        let mut s = Store::open(&path).unwrap(); // idempotent
        let all = s.load_threads().unwrap();
        let get = |id: &str| all.iter().find(|t| t.id == id).unwrap();
        assert!(!get("old").ultracode, "existing threads default to off");
        assert!(get("uc").ultracode);
        assert!(!get("old").archived && get("uc").archived);
        // Recent starts with the threads that ran here.
        assert_eq!((get("old").visited_at, get("ran").visited_at), (0, 5));
        assert_eq!(s.load_summaries(1).unwrap(), [summary], "kept on reopen");
    }

    /// A summary with every field set, `n` making it distinct.
    fn cached(path: &str, n: u64) -> CachedSummary {
        CachedSummary {
            path: path.into(),
            // u64 values above i64::MAX survive as their bit pattern.
            dev: u64::MAX - n,
            ino: (1 << 63) + n,
            size: 1_000 + n,
            mtime_ns: -1_700_000_000_123_456_789 + n as i64,
            summary: SessionSummary {
                session_id: format!("s{n}"),
                cwd: "/home/u/proj".into(),
                title: format!("Title {n}: ünïcode ✓"),
                updated_at: 1_700_000_000_000 + n as i64,
                message_count: u32::MAX - n as u32,
                path: path.into(),
            },
        }
    }

    fn sorted(mut v: Vec<CachedSummary>) -> Vec<CachedSummary> {
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }

    #[test]
    fn summaries_round_trip() {
        let mut s = Store::open_in_memory().unwrap();
        assert!(s.load_summaries(1).unwrap().is_empty());
        let (a, b) = (cached("/p/x/a.jsonl", 1), cached("/p/x/b.jsonl", 2));
        s.apply_summary_changes(&SummaryChanges {
            changed: vec![a.clone(), b.clone()],
            removed: vec!["/p/x/never-stored.jsonl".into()],
        })
        .unwrap();
        assert_eq!(s.load_summaries(1).unwrap(), sorted(vec![a.clone(), b]));

        // A changed file is overwritten, a removed one deleted.
        let mut a2 = cached("/p/x/a.jsonl", 7);
        a2.summary.title = "Grown".into();
        s.apply_summary_changes(&SummaryChanges {
            changed: vec![a2.clone()],
            removed: vec!["/p/x/b.jsonl".into()],
        })
        .unwrap();
        assert_eq!(s.load_summaries(1).unwrap(), [a2.clone()]);

        // Paths that aren't UTF-8 are not stored.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"/p/\xff/c.jsonl"));
            let mut c = cached("/", 3);
            c.path = odd.clone();
            c.summary.path = odd.clone();
            s.apply_summary_changes(&SummaryChanges {
                changed: vec![c],
                removed: vec![odd],
            })
            .unwrap();
            assert_eq!(s.load_summaries(1).unwrap(), [a2]);
        }
    }

    #[test]
    fn summaries_of_another_format_are_dropped() {
        let mut s = Store::open_in_memory().unwrap();
        s.load_summaries(1).unwrap();
        let a = cached("/p/x/a.jsonl", 1);
        s.apply_summary_changes(&SummaryChanges {
            changed: vec![a.clone()],
            removed: vec![],
        })
        .unwrap();
        assert_eq!(s.load_summaries(1).unwrap(), std::slice::from_ref(&a));
        assert!(s.load_summaries(2).unwrap().is_empty());
        // Deleted, not just hidden: going back doesn't bring them back.
        assert!(s.load_summaries(1).unwrap().is_empty());
        s.apply_summary_changes(&SummaryChanges {
            changed: vec![a.clone()],
            removed: vec![],
        })
        .unwrap();
        assert_eq!(s.load_summaries(1).unwrap(), [a]);
    }

    #[test]
    fn applies_summary_changes_all_or_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        s.load_summaries(1).unwrap();
        let (old, pinned) = (cached("/p/x/old.jsonl", 1), cached("/p/x/pinned.jsonl", 2));
        s.apply_summary_changes(&SummaryChanges {
            changed: vec![old.clone(), pinned.clone()],
            removed: vec![],
        })
        .unwrap();
        s.conn
            .execute_batch(
                "CREATE TEMP TRIGGER refuse BEFORE DELETE ON session_summary
                 WHEN OLD.path = '/p/x/pinned.jsonl'
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        // The new row is written and `old` deleted before the last delete
        // fails: none of the batch is kept.
        let failed = s.apply_summary_changes(&SummaryChanges {
            changed: vec![cached("/p/x/new.jsonl", 3)],
            removed: vec![old.path.clone(), pinned.path.clone()],
        });
        assert!(failed.is_err());
        assert_eq!(s.load_summaries(1).unwrap(), [old, pinned]);
    }

    #[test]
    fn saves_threads_all_or_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        s.insert_thread(&thread("old", None)).unwrap();
        let mut renamed = thread("old", None);
        renamed.title = Some("renamed".into());
        s.save_threads(&[thread("a", None), thread("b", None)], &[renamed])
            .unwrap();
        // "a" exists: the whole batch fails, "c" included.
        assert!(
            s.save_threads(&[thread("c", None), thread("a", None)], &[])
                .is_err()
        );
        let all = s.load_threads().unwrap();
        let mut ids: Vec<&str> = all.iter().map(|t| t.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["a", "b", "old"]);
        let old = all.iter().find(|t| t.id == "old").unwrap();
        assert_eq!(old.title.as_deref(), Some("renamed"));
    }

    #[test]
    fn settings_overlay_defaults() {
        let s = Store::open_in_memory().unwrap();
        s.set_setting("sound", "false").unwrap();
        s.set_setting("custom", "1").unwrap();
        let all = s.settings().unwrap();
        assert!(all.contains(&("sound".into(), "false".into())));
        assert!(all.contains(&("return_to_parent".into(), "true".into())));
        assert_eq!(all.last().unwrap().0, "custom");
    }
}
