//! `review.db` (REVIEW-SPEC §4): reviews, viewed marks and comments, next to
//! `burrow.db` and opened only by the review module. Threads stay in
//! `burrow.db`; this file only refers to their ids.

use std::path::Path;

use anyhow::Result;
use burrow_protocol::review::{
    Comment, CommentKind, CommentState, FileView, Review, ReviewState, Side, SourceKind,
};
use rusqlite::{Connection, OptionalExtension, Row, params};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS review (
  id             TEXT PRIMARY KEY,
  title          TEXT NOT NULL,
  repo_path      TEXT NOT NULL,
  source_kind    TEXT NOT NULL,
  source_ref     TEXT NOT NULL,
  target_ref     TEXT NOT NULL,
  pr_url         TEXT,
  remote         TEXT NOT NULL,
  head_sha       TEXT NOT NULL,
  merge_base_sha TEXT NOT NULL,
  worktree_path  TEXT,
  scratch_path   TEXT NOT NULL,
  context_text   TEXT NOT NULL DEFAULT '',
  root_thread_id TEXT NOT NULL DEFAULT '',
  tour_json      TEXT,
  no_tour        INTEGER NOT NULL DEFAULT 0,
  state          TEXT NOT NULL,
  created_at     INTEGER NOT NULL,
  updated_at     INTEGER NOT NULL,
  -- The ref the source was fetched as (e.g. refs/pull/42/head).
  fetch_ref      TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS review_file_view (
  review_id TEXT NOT NULL REFERENCES review(id),
  path      TEXT NOT NULL,
  blob_sha  TEXT NOT NULL,
  PRIMARY KEY (review_id, path)
);

CREATE TABLE IF NOT EXISTS review_comment (
  id          TEXT PRIMARY KEY,
  review_id   TEXT NOT NULL REFERENCES review(id),
  kind        TEXT NOT NULL,
  path        TEXT NOT NULL,
  side        TEXT NOT NULL,
  line_start  INTEGER NOT NULL,
  line_end    INTEGER NOT NULL,
  anchor_sha  TEXT NOT NULL,
  quote       TEXT NOT NULL,
  body        TEXT NOT NULL,
  state       TEXT NOT NULL,
  thread_id   TEXT,
  summary     TEXT,
  was_sent    INTEGER NOT NULL DEFAULT 0,
  -- The whole anchored lines when written, for re-anchoring on Refresh.
  anchor_text TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS review_comment_review ON review_comment(review_id);
CREATE INDEX IF NOT EXISTS review_comment_thread ON review_comment(thread_id);

CREATE TABLE IF NOT EXISTS review_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
"#;

/// A review row with what the wire type leaves out.
#[derive(Debug, Clone)]
pub struct Row_ {
    pub review: Review,
    pub fetch_ref: String,
}

pub struct ReviewStore {
    db: Connection,
}

fn kind_s(k: SourceKind) -> &'static str {
    match k {
        SourceKind::Uncommitted => "uncommitted",
        SourceKind::Branches => "branches",
        SourceKind::PrUrl => "pr_url",
    }
}

fn kind_p(s: &str) -> SourceKind {
    match s {
        "uncommitted" => SourceKind::Uncommitted,
        "pr_url" => SourceKind::PrUrl,
        _ => SourceKind::Branches,
    }
}

fn side_s(s: Side) -> &'static str {
    match s {
        Side::Old => "old",
        Side::New => "new",
    }
}

fn side_p(s: &str) -> Side {
    if s == "old" { Side::Old } else { Side::New }
}

fn ckind_s(k: CommentKind) -> &'static str {
    match k {
        CommentKind::Ask => "ask",
        CommentKind::Note => "note",
    }
}

fn cstate_s(s: CommentState) -> &'static str {
    match s {
        CommentState::Draft => "draft",
        CommentState::Sent => "sent",
        CommentState::Answered => "answered",
        CommentState::Outdated => "outdated",
    }
}

fn cstate_p(s: &str) -> CommentState {
    match s {
        "sent" => CommentState::Sent,
        "answered" => CommentState::Answered,
        "outdated" => CommentState::Outdated,
        _ => CommentState::Draft,
    }
}

fn review_of(r: &Row) -> rusqlite::Result<Row_> {
    let tour: Option<String> = r.get("tour_json")?;
    let worktree: Option<String> = r.get("worktree_path")?;
    let repo: String = r.get("repo_path")?;
    let state: String = r.get("state")?;
    Ok(Row_ {
        review: Review {
            id: r.get("id")?,
            title: r.get("title")?,
            code_path: worktree.clone().unwrap_or_else(|| repo.clone()),
            repo_path: repo,
            source_kind: kind_p(&r.get::<_, String>("source_kind")?),
            source_ref: r.get("source_ref")?,
            target_ref: r.get("target_ref")?,
            pr_url: r.get("pr_url")?,
            remote: r.get("remote")?,
            head_sha: r.get("head_sha")?,
            merge_base_sha: r.get("merge_base_sha")?,
            worktree_path: worktree,
            scratch_path: r.get("scratch_path")?,
            context_text: r.get("context_text")?,
            root_thread_id: r.get("root_thread_id")?,
            tour: tour.and_then(|t| serde_json::from_str(&t).ok()),
            no_tour: r.get::<_, i64>("no_tour")? != 0,
            state: if state == "archived" {
                ReviewState::Archived
            } else {
                ReviewState::Active
            },
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
            comments: Vec::new(),
            viewed: Vec::new(),
            dirty: Vec::new(),
        },
        fetch_ref: r.get("fetch_ref")?,
    })
}

/// A comment with the anchored lines as written.
#[derive(Debug, Clone)]
pub struct StoredComment {
    pub comment: Comment,
    pub anchor_text: String,
}

fn comment_of(r: &Row) -> rusqlite::Result<StoredComment> {
    Ok(StoredComment {
        comment: Comment {
            id: r.get("id")?,
            review_id: r.get("review_id")?,
            kind: if r.get::<_, String>("kind")? == "note" {
                CommentKind::Note
            } else {
                CommentKind::Ask
            },
            path: r.get("path")?,
            side: side_p(&r.get::<_, String>("side")?),
            line_start: r.get("line_start")?,
            line_end: r.get("line_end")?,
            anchor_sha: r.get("anchor_sha")?,
            quote: r.get("quote")?,
            body: r.get("body")?,
            state: cstate_p(&r.get::<_, String>("state")?),
            thread_id: r.get("thread_id")?,
            summary: r.get("summary")?,
            was_sent: r.get::<_, i64>("was_sent")? != 0,
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
        },
        anchor_text: r.get("anchor_text")?,
    })
}

impl ReviewStore {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db })
    }

    pub fn reviews(&self) -> Result<Vec<Row_>> {
        let mut q = self
            .db
            .prepare("SELECT * FROM review ORDER BY updated_at DESC")?;
        let rows = q
            .query_map([], review_of)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn review(&self, id: &str) -> Result<Option<Row_>> {
        Ok(self
            .db
            .query_row("SELECT * FROM review WHERE id = ?1", [id], review_of)
            .optional()?)
    }

    /// Inserts or replaces the review row (not its comments or views).
    pub fn put_review(&self, r: &Review, fetch_ref: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO review (id, title, repo_path, source_kind, source_ref, \
             target_ref, pr_url, remote, head_sha, merge_base_sha, worktree_path, scratch_path, \
             context_text, root_thread_id, tour_json, no_tour, state, created_at, updated_at, \
             fetch_ref) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
            params![
                r.id,
                r.title,
                r.repo_path,
                kind_s(r.source_kind),
                r.source_ref,
                r.target_ref,
                r.pr_url,
                r.remote,
                r.head_sha,
                r.merge_base_sha,
                r.worktree_path,
                r.scratch_path,
                r.context_text,
                r.root_thread_id,
                r.tour.as_ref().map(|t| serde_json::to_string(t).unwrap()),
                r.no_tour as i64,
                if r.state == ReviewState::Archived {
                    "archived"
                } else {
                    "active"
                },
                r.created_at,
                r.updated_at,
                fetch_ref,
            ],
        )?;
        Ok(())
    }

    /// A review and everything of it.
    pub fn delete_review(&self, id: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM review_comment WHERE review_id = ?1", [id])?;
        self.db
            .execute("DELETE FROM review_file_view WHERE review_id = ?1", [id])?;
        self.db.execute("DELETE FROM review WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn comments(&self, review_id: &str) -> Result<Vec<StoredComment>> {
        let mut q = self.db.prepare(
            "SELECT * FROM review_comment WHERE review_id = ?1 ORDER BY path, line_start, created_at",
        )?;
        let rows = q
            .query_map([review_id], comment_of)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn comment(&self, id: &str) -> Result<Option<StoredComment>> {
        Ok(self
            .db
            .query_row(
                "SELECT * FROM review_comment WHERE id = ?1",
                [id],
                comment_of,
            )
            .optional()?)
    }

    /// The comment whose Ask became thread `thread`.
    pub fn comment_by_thread(&self, thread: &str) -> Result<Option<StoredComment>> {
        Ok(self
            .db
            .query_row(
                "SELECT * FROM review_comment WHERE thread_id = ?1",
                [thread],
                comment_of,
            )
            .optional()?)
    }

    pub fn put_comment(&self, c: &Comment, anchor_text: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO review_comment (id, review_id, kind, path, side, line_start, \
             line_end, anchor_sha, quote, body, state, thread_id, summary, was_sent, anchor_text, \
             created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                c.id,
                c.review_id,
                ckind_s(c.kind),
                c.path,
                side_s(c.side),
                c.line_start,
                c.line_end,
                c.anchor_sha,
                c.quote,
                c.body,
                cstate_s(c.state),
                c.thread_id,
                c.summary,
                c.was_sent as i64,
                anchor_text,
                c.created_at,
                c.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_comment(&self, id: &str) -> Result<bool> {
        Ok(self
            .db
            .execute("DELETE FROM review_comment WHERE id = ?1", [id])?
            > 0)
    }

    pub fn views(&self, review_id: &str) -> Result<Vec<FileView>> {
        let mut q = self.db.prepare(
            "SELECT path, blob_sha FROM review_file_view WHERE review_id = ?1 ORDER BY path",
        )?;
        let rows = q
            .query_map([review_id], |r| {
                Ok(FileView {
                    path: r.get(0)?,
                    blob_sha: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn set_view(&self, review_id: &str, path: &str, blob: Option<&str>) -> Result<()> {
        match blob {
            Some(b) => self.db.execute(
                "INSERT OR REPLACE INTO review_file_view (review_id, path, blob_sha) VALUES (?1,?2,?3)",
                params![review_id, path, b],
            )?,
            None => self.db.execute(
                "DELETE FROM review_file_view WHERE review_id = ?1 AND path = ?2",
                params![review_id, path],
            )?,
        };
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Option<String> {
        self.db
            .query_row("SELECT value FROM review_meta WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO review_meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }
}
