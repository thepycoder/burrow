//! The review window (docs/REVIEW-SPEC.md §8): a second kind of Burrow
//! window, `burrow-ui --review [repo]`, on the same connection code and
//! [`State`]. It shows one file at a time (diff, before only, after only)
//! with comment cards under their lines; threads stay in the chat window.
//!
//! The diff is drawn by rune-kit's `DiffView`: first from the hunks of the
//! daemon's diff summary, then, once both sides of the file have arrived,
//! from the whole texts so unchanged ranges can be expanded.

#[doc(hidden)]
pub mod demo;
pub mod editor;

use std::collections::HashMap;
use std::rc::Rc;

use burrow_protocol::review::{
    self as rv, AgentChoice, Comment, CommentDraft, CommentKind, CommentState, DiffFile,
    ExportTarget, FileStatus, RepoInfo, Review, ReviewClientMsg, ReviewServerMsg, ReviewState,
    Source, SourceKind,
};
use burrow_protocol::{ClientMsg, ServerEvent, UiIntent};
use rune::{KeyEvent, TextEdit, Tx};
use rune_kit::diff::{self as kd, Annotation, DiffState, FileDiff, LineRange, LineRef};

use crate::State;

/// What the centre shows of the current file (keys `1`/`2`/`3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Diff,
    Before,
    After,
}

/// One side of one file, as fetched from the daemon.
#[derive(Debug, Clone)]
pub enum Text {
    Loading,
    /// The file doesn't exist on that side.
    Missing,
    Binary,
    Ready(Rc<str>),
}

/// The comment box under the lines it's about.
#[derive(Debug)]
pub struct Compose {
    pub path: String,
    pub side: rv::Side,
    pub start: u32,
    pub end: u32,
    pub quote: String,
    pub kind: CommentKind,
    pub edit: TextEdit,
    /// Editing this comment.
    pub id: Option<String>,
    /// The comment was sent (an Ask with a branch): only its text changes.
    pub sent: bool,
}

/// Open any file (`Ctrl+P`).
#[derive(Debug, Default)]
pub struct Finder {
    pub edit: TextEdit,
    pub paths: Vec<String>,
    /// The query last sent.
    pub sent: Option<String>,
}

/// The new-review form.
#[derive(Debug)]
pub struct Picker {
    pub repo: TextEdit,
    pub kind: SourceKind,
    pub source: TextEdit,
    pub target: TextEdit,
    pub pr: TextEdit,
    pub context: TextEdit,
    pub backend: Option<String>,
    pub info: Option<RepoInfo>,
    /// The Create request in flight.
    pub creating: Option<u64>,
    pub error: Option<String>,
    pub show_archived: bool,
}

impl Default for Picker {
    fn default() -> Self {
        Picker {
            repo: TextEdit::new(""),
            kind: SourceKind::Branches,
            source: TextEdit::new(""),
            target: TextEdit::new(""),
            pr: TextEdit::new(""),
            context: TextEdit::new(""),
            backend: None,
            info: None,
            creating: None,
            error: None,
            show_archived: false,
        }
    }
}

/// What the diff state was last built from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shown {
    path: String,
    mode: Mode,
    full: bool,
}

/// A pending jump: to this line of the current file once it's drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Jump {
    side: rv::Side,
    line: u32,
}

#[derive(Default)]
pub struct ReviewUi {
    /// This window is a review window.
    pub on: bool,
    /// Set by the view: dark theme (for the diff's annotation builders).
    pub dark: std::cell::Cell<bool>,
    /// What a text field edits when what it belongs to just went away.
    pub scratch: TextEdit,
    /// `--review <repo>`: preselected in the picker, and its active review
    /// opened if there's one.
    pub repo_hint: Option<String>,
    pub reviews: Option<Vec<Review>>,
    pub picker: Picker,
    pub current: Option<Review>,
    /// The diff summary of `current` (None until it arrives).
    pub files: Option<Vec<DiffFile>>,
    pub file: Option<String>,
    pub mode: Mode,
    texts: HashMap<(String, rv::Side), Text>,
    pub diff: DiffState,
    shown: Option<Shown>,
    jump: Option<Jump>,
    pub compose: Option<Compose>,
    pub finder: Option<Finder>,
    /// A Reveal for a review not open yet: (repo, path, line).
    pending_reveal: Option<(String, String, Option<u32>)>,
    pub export_menu: bool,
    /// Export requests: req → copy the markdown to the clipboard.
    copy_export: Option<u64>,
    /// A line of feedback in the header (saved to…, copied, errors).
    pub notice: Option<String>,
    pub show_dirty: bool,
    pub editor: editor::EditorConfig,
    /// `--addr` as given (the daemon's machine for Open in editor).
    pub addr: Option<String>,
    /// The comment last jumped to with `]`/`[`.
    comment_at: Option<String>,
}

impl ReviewUi {
    pub fn id(&self) -> Option<&str> {
        self.current.as_ref().map(|r| r.id.as_str())
    }

    pub fn entry(&self, path: &str) -> Option<&DiffFile> {
        self.files.as_ref()?.iter().find(|f| f.path == path)
    }

    /// The diff's files in tour order: the tour's stops first, in its
    /// order, then the rest as git lists them.
    pub fn ordered(&self) -> Vec<&DiffFile> {
        let Some(files) = &self.files else {
            return Vec::new();
        };
        let mut out: Vec<&DiffFile> = Vec::with_capacity(files.len());
        if let Some(tour) = self.current.as_ref().and_then(|r| r.tour.as_ref()) {
            for stop in tour {
                if let Some(f) = files.iter().find(|f| f.path == stop.path)
                    && !out.iter().any(|o| o.path == f.path)
                {
                    out.push(f);
                }
            }
        }
        for f in files {
            if !out.iter().any(|o| o.path == f.path) {
                out.push(f);
            }
        }
        out
    }

    pub fn tour_note(&self, path: &str) -> Option<&str> {
        self.current
            .as_ref()?
            .tour
            .as_ref()?
            .iter()
            .find(|s| s.path == path)
            .map(|s| s.note.as_str())
            .filter(|n| !n.trim().is_empty())
    }

    pub fn viewed(&self, path: &str) -> bool {
        self.current
            .as_ref()
            .is_some_and(|r| r.viewed.iter().any(|v| v.path == path))
    }

    /// Comments on the file shown as `path` (a renamed file's old side
    /// goes by its old path).
    pub fn comments_on(&self, path: &str) -> impl Iterator<Item = &Comment> {
        let old = self
            .entry(path)
            .and_then(|e| Self::side_path(e, rv::Side::Old))
            .unwrap_or_else(|| path.to_string());
        let path = path.to_string();
        self.current
            .iter()
            .flat_map(|r| r.comments.iter())
            .filter(move |c| c.path == path || (c.side == rv::Side::Old && c.path == old))
    }

    pub fn comment(&self, id: &str) -> Option<&Comment> {
        self.current.as_ref()?.comments.iter().find(|c| c.id == id)
    }

    /// The mode the current file is drawn in: a file outside the diff only
    /// has its head side.
    pub fn effective_mode(&self) -> Mode {
        match &self.file {
            Some(p) if self.entry(p).is_none() => Mode::After,
            _ => self.mode,
        }
    }

    pub fn text(&self, path: &str, side: rv::Side) -> Option<&Text> {
        self.texts.get(&(path.to_string(), side))
    }

    /// Path of `entry` on `side` (renames: the old path), if it exists there.
    pub fn side_path(entry: &DiffFile, side: rv::Side) -> Option<String> {
        match (side, entry.status) {
            (rv::Side::Old, FileStatus::Added) | (rv::Side::New, FileStatus::Deleted) => None,
            (rv::Side::Old, FileStatus::Renamed) => {
                Some(entry.old_path.clone().unwrap_or_else(|| entry.path.clone()))
            }
            _ => Some(entry.path.clone()),
        }
    }

    /// Line ranges of the current file's changes on `side` (for the chips
    /// above the before / after views).
    pub fn changed_ranges(&self, side: rv::Side) -> Vec<(u32, u32)> {
        let Some(e) = self.file.as_deref().and_then(|p| self.entry(p)) else {
            return Vec::new();
        };
        let want = match side {
            rv::Side::Old => rv::LineKind::Del,
            rv::Side::New => rv::LineKind::Add,
        };
        let mut out: Vec<(u32, u32)> = Vec::new();
        for h in &e.hunks {
            for l in &h.lines {
                let n = match side {
                    rv::Side::Old => l.old,
                    rv::Side::New => l.new,
                };
                if l.kind != want {
                    continue;
                }
                let Some(n) = n else { continue };
                match out.last_mut() {
                    Some((_, b)) if *b + 1 == n => *b = n,
                    _ => out.push((n, n)),
                }
            }
        }
        out
    }

    /// The file from the summary's hunks (no whole texts: not expandable).
    fn from_hunks(e: &DiffFile) -> Option<FileDiff> {
        let old = Self::side_path(e, rv::Side::Old);
        let new = Self::side_path(e, rv::Side::New);
        let mut p = String::new();
        p.push_str(&match &old {
            Some(o) => format!("--- a/{o}\n"),
            None => "--- /dev/null\n".into(),
        });
        p.push_str(&match &new {
            Some(n) => format!("+++ b/{n}\n"),
            None => "+++ /dev/null\n".into(),
        });
        for h in &e.hunks {
            p.push_str(&format!(
                "@@ -{},{} +{},{} @@ {}\n",
                h.old_start, h.old_lines, h.new_start, h.new_lines, h.header
            ));
            for l in &h.lines {
                p.push(match l.kind {
                    rv::LineKind::Context => ' ',
                    rv::LineKind::Add => '+',
                    rv::LineKind::Del => '-',
                });
                p.push_str(&l.text);
                p.push('\n');
            }
        }
        if e.hunks.is_empty() {
            return None;
        }
        kd::parse(&p).into_iter().next()
    }

    /// A whole file as one unchanged hunk: the before / after views.
    fn whole(path: &str, text: &str) -> Option<FileDiff> {
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            return None;
        }
        let n = lines.len();
        let mut p = format!("--- a/{path}\n+++ b/{path}\n@@ -1,{n} +1,{n} @@\n");
        for l in lines {
            p.push(' ');
            p.push_str(l);
            p.push('\n');
        }
        kd::parse(&p).into_iter().next()
    }

    fn ready(&self, path: &Option<String>, side: rv::Side) -> Option<Rc<str>> {
        match path {
            None => Some(Rc::from("")),
            Some(p) => match self.text(p, side) {
                Some(Text::Ready(t)) => Some(t.clone()),
                Some(Text::Missing) => Some(Rc::from("")),
                _ => None,
            },
        }
    }

    /// Builds the diff state for the current file and mode, if what it
    /// would show changed; then the annotations.
    fn rebuild(&mut self) {
        let Some(path) = self.file.clone() else {
            if self.shown.take().is_some() {
                self.diff.set_files(Vec::new());
            }
            return;
        };
        let mode = self.effective_mode();
        let entry = self.entry(&path).cloned();
        let (fd, full) = match (mode, &entry) {
            (Mode::Diff, Some(e)) if e.binary || e.too_large => (None, true),
            (Mode::Diff, Some(e)) => {
                let (op, np) = (
                    Self::side_path(e, rv::Side::Old),
                    Self::side_path(e, rv::Side::New),
                );
                match (
                    self.ready(&op, rv::Side::Old),
                    self.ready(&np, rv::Side::New),
                ) {
                    (Some(o), Some(n)) => (
                        Some(FileDiff::between_with_context(op, np, &o, &n, 3)),
                        true,
                    ),
                    _ => (Self::from_hunks(e), false),
                }
            }
            (Mode::Before | Mode::After, _) => {
                let side = if mode == Mode::Before {
                    rv::Side::Old
                } else {
                    rv::Side::New
                };
                let p = match &entry {
                    Some(e) => Self::side_path(e, side),
                    None => Some(path.clone()),
                };
                match p.as_ref().and_then(|p| self.text(p, side)) {
                    Some(Text::Ready(t)) => (Self::whole(p.as_deref().unwrap_or(&path), t), true),
                    _ => (None, false),
                }
            }
            (Mode::Diff, None) => (None, false),
        };
        let key = Shown {
            path: path.clone(),
            mode,
            full,
        };
        if self.shown.as_ref() != Some(&key) {
            self.diff.set_files(fd.into_iter().collect());
            self.shown = Some(key);
        }
        self.annotate();
    }

    /// Comment cards (and the comment box) under their last lines.
    fn annotate(&mut self) {
        let Some(path) = self.file.clone() else {
            return;
        };
        let mode = self.effective_mode();
        let shows = |side: rv::Side| match mode {
            Mode::Diff => true,
            Mode::Before => side == rv::Side::Old,
            Mode::After => side == rv::Side::New,
        };
        let mut a: Vec<Annotation> = self
            .comments_on(&path)
            .filter(|c| c.state != CommentState::Outdated && shows(c.side))
            .filter(|c| self.compose.as_ref().and_then(|k| k.id.as_deref()) != Some(&c.id))
            .map(|c| {
                Annotation::new(
                    0,
                    LineRef::new(kside(c.side), c.line_end),
                    format!("c:{}", c.id),
                )
            })
            .collect();
        if let Some(k) = &self.compose
            && k.path == path
        {
            a.push(Annotation::new(
                0,
                LineRef::new(kside(k.side), k.end),
                "compose",
            ));
        }
        if self.diff.files().is_empty() {
            a.clear();
        }
        self.diff.set_annotations(a);
    }

    /// Asks for what the current file's view needs.
    fn wants(&self) -> Vec<(String, rv::Side)> {
        let Some(path) = &self.file else {
            return Vec::new();
        };
        let mut out = Vec::new();
        match self.entry(path) {
            Some(e) if e.binary || e.too_large => {}
            Some(e) => {
                let sides: &[rv::Side] = match self.mode {
                    Mode::Diff => &[rv::Side::Old, rv::Side::New],
                    Mode::Before => &[rv::Side::Old],
                    Mode::After => &[rv::Side::New],
                };
                for &s in sides {
                    if let Some(p) = Self::side_path(e, s) {
                        out.push((p, s));
                    }
                }
            }
            None => out.push((path.clone(), rv::Side::New)),
        }
        out.retain(|k| !self.texts.contains_key(k));
        out
    }

    /// The absolute path of `rel` in the reviewed code (the worktree root
    /// for `None`).
    pub fn abs(&self, rel: Option<&str>) -> Option<String> {
        let root = self
            .current
            .as_ref()?
            .code_path
            .trim_end_matches('/')
            .to_string();
        Some(match rel {
            Some(p) if p.starts_with('/') => p.to_string(),
            Some(p) => format!("{root}/{p}"),
            None => root,
        })
    }

    /// `path` (absolute, or relative to the repo or worktree) relative to
    /// the current review's code.
    fn relative(&self, path: &str) -> String {
        let Some(r) = &self.current else {
            return path.to_string();
        };
        for root in [
            r.code_path.as_str(),
            r.repo_path.as_str(),
            r.worktree_path.as_deref().unwrap_or(""),
        ] {
            let root = root.trim_end_matches('/');
            if !root.is_empty()
                && let Some(rest) = path.strip_prefix(root).and_then(|p| p.strip_prefix('/'))
            {
                return rest.to_string();
            }
        }
        path.trim_start_matches("./").to_string()
    }

    fn matches_repo(r: &Review, repo: &str) -> bool {
        let repo = repo.trim_end_matches('/');
        [
            Some(r.repo_path.as_str()),
            r.worktree_path.as_deref(),
            Some(r.code_path.as_str()),
            Some(r.scratch_path.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|p| {
            let p = p.trim_end_matches('/');
            !p.is_empty() && (repo == p || repo.starts_with(&format!("{p}/")))
        })
    }
}

pub fn kside(s: rv::Side) -> kd::Side {
    match s {
        rv::Side::Old => kd::Side::Old,
        rv::Side::New => kd::Side::New,
    }
}

pub fn pside(s: kd::Side) -> rv::Side {
    match s {
        kd::Side::Old => rv::Side::Old,
        kd::Side::New => rv::Side::New,
    }
}

fn rmsg(m: ReviewClientMsg) -> ClientMsg {
    ClientMsg::Review(m)
}

/// The short label of a comment's state, as cards show it.
pub fn state_label(c: &Comment) -> &'static str {
    match (c.kind, c.state) {
        (_, CommentState::Outdated) => "outdated",
        (CommentKind::Note, _) => "note",
        (CommentKind::Ask, CommentState::Draft) => "draft",
        (CommentKind::Ask, CommentState::Sent) => "thinking",
        (CommentKind::Ask, CommentState::Answered) => "answered",
    }
}

impl State {
    /// Makes this a review window (`--review [repo]`).
    pub fn enter_review(&mut self, repo: Option<String>) {
        self.review.on = true;
        self.review.editor = editor::EditorConfig::load();
        if let Some(r) = repo.filter(|r| !r.trim().is_empty()) {
            self.review.picker.repo = TextEdit::new(&r);
            self.review.repo_hint = Some(r);
        }
        self.title = String::new();
    }

    /// A new connection: say what we are, list reviews, re-open the one on
    /// screen.
    pub(crate) fn review_connected(&mut self) {
        if !self.review.on {
            return;
        }
        self.send(rmsg(ReviewClientMsg::List));
        if let Some(id) = self.review.id().map(str::to_string) {
            self.send(rmsg(ReviewClientMsg::Open { id: id.clone() }));
            self.send(rmsg(ReviewClientMsg::Diff { id }));
        } else if let Some(r) = self.review.repo_hint.clone() {
            self.send(rmsg(ReviewClientMsg::Inspect { repo: r }));
        }
    }

    /// Applies the review part of a daemon message.
    pub(crate) fn review_apply(&mut self, ev: &ServerEvent, tx: &mut Tx) {
        match ev {
            ServerEvent::Review(m) if self.review.on => self.review_msg(m, tx),
            ServerEvent::Error { req, message, .. } if self.review.on => {
                if req.is_some() && self.review.picker.creating == *req {
                    self.review.picker.creating = None;
                    self.review.picker.error = Some(message.clone());
                }
                if req.is_some() && self.review.copy_export == *req {
                    self.review.copy_export = None;
                }
            }
            _ => {}
        }
    }

    fn review_msg(&mut self, m: &ReviewServerMsg, tx: &mut Tx) {
        match m {
            ReviewServerMsg::Reviews { reviews } => {
                self.review.reviews = Some(reviews.clone());
                if self.review.current.is_none() {
                    // A window opened on a repo: its active review, if any.
                    let repo = self
                        .review
                        .pending_reveal
                        .as_ref()
                        .map(|(r, _, _)| r.clone())
                        .or_else(|| self.review.repo_hint.clone());
                    if let Some(repo) = repo
                        && let Some(r) = reviews
                            .iter()
                            .filter(|r| r.state == ReviewState::Active)
                            .find(|r| ReviewUi::matches_repo(r, &repo))
                    {
                        let id = r.id.clone();
                        self.open_review(&id, tx);
                    }
                }
            }
            ReviewServerMsg::Review { review } => {
                if let Some(list) = &mut self.review.reviews {
                    match list.iter_mut().find(|r| r.id == review.id) {
                        Some(r) => *r = review.clone(),
                        None => list.insert(0, review.clone()),
                    }
                }
                let created = self.review.picker.creating.is_some()
                    && self.review.id() != Some(review.id.as_str());
                if created {
                    self.review.picker.creating = None;
                    self.review.picker.error = None;
                    self.review.current = Some(review.clone());
                    let id = review.id.clone();
                    self.open_review(&id, tx);
                    return;
                }
                if self.review.id() == Some(review.id.as_str()) {
                    let old_head = self
                        .review
                        .current
                        .as_ref()
                        .map(|r| r.head_sha.clone())
                        .unwrap_or_default();
                    self.review.current = Some(review.clone());
                    if old_head != review.head_sha {
                        // Refreshed onto a new head: everything is fetched again.
                        self.review.texts.clear();
                        self.review.shown = None;
                        self.send(rmsg(ReviewClientMsg::Diff {
                            id: review.id.clone(),
                        }));
                    }
                    self.review.annotate();
                    self.set_review_title(tx);
                }
            }
            ReviewServerMsg::DiffSummary { id, files } if self.review.id() == Some(id) => {
                self.review.files = Some(files.clone());
                // The file on screen stays (it may be outside the diff,
                // opened with Ctrl+P); else the tour's first.
                let first = self.review.ordered().first().map(|f| f.path.clone());
                if let Some(p) = self.review.file.clone().or(first) {
                    self.review.shown = None;
                    self.show_file(&p, tx);
                }
                // A Reveal that waited for the review.
                if let Some((_, path, line)) = self.review.pending_reveal.take() {
                    self.reveal_path(&path, line, tx);
                }
            }
            ReviewServerMsg::FileText {
                id,
                path,
                side,
                text,
                binary,
            } if self.review.id() == Some(id) => {
                let t = match (text, binary) {
                    (_, true) => Text::Binary,
                    (Some(t), _) => Text::Ready(Rc::from(t.as_str())),
                    (None, _) => Text::Missing,
                };
                self.review.texts.insert((path.clone(), *side), t);
                self.review.rebuild();
                self.do_jump(tx);
            }
            ReviewServerMsg::Paths { id, paths, query } if self.review.id() == Some(id) => {
                if let Some(f) = &mut self.review.finder
                    && f.edit.text == *query
                {
                    f.paths = paths.clone();
                }
            }
            ReviewServerMsg::RepoInfo { info } => {
                let p = &mut self.review.picker;
                if p.target.text.trim().is_empty() {
                    p.target = TextEdit::new(&info.default_target);
                }
                if p.source.text.trim().is_empty() && info.current_branch != info.default_target {
                    p.source = TextEdit::new(&info.current_branch);
                }
                p.info = Some(info.clone());
            }
            ReviewServerMsg::ExportDone {
                markdown,
                path,
                thread,
                ..
            } => {
                self.review.export_menu = false;
                if self.review.copy_export.take().is_some() {
                    tx.copy(markdown.clone());
                    self.review.notice = Some("Review copied as Markdown.".into());
                } else if let Some(p) = path {
                    self.review.notice = Some(format!("Saved to {p}"));
                } else if thread.is_some() {
                    self.review.notice = Some("Exported to a new chat thread.".into());
                }
            }
            _ => {}
        }
    }

    fn set_review_title(&mut self, tx: &mut Tx) {
        let title = match &self.review.current {
            Some(r) => format!("{} — Burrow Review", r.title),
            None => "Burrow Review".into(),
        };
        if title != self.title {
            tx.set_title(title.clone());
            self.title = title;
        }
    }

    /// Opens review `id` in this window.
    pub fn open_review(&mut self, id: &str, tx: &mut Tx) {
        if let Some(old) = self.review.id().map(str::to_string)
            && old != id
        {
            self.send(rmsg(ReviewClientMsg::Close { id: old }));
        }
        let found = self
            .review
            .reviews
            .iter()
            .flatten()
            .find(|r| r.id == id)
            .cloned()
            .or_else(|| self.review.current.clone().filter(|r| r.id == id));
        let r = &mut self.review;
        r.current = found;
        r.files = None;
        r.file = None;
        r.texts.clear();
        r.shown = None;
        r.compose = None;
        r.finder = None;
        r.notice = None;
        r.export_menu = false;
        r.diff.set_files(Vec::new());
        self.send(rmsg(ReviewClientMsg::Open { id: id.to_string() }));
        self.send(rmsg(ReviewClientMsg::Diff { id: id.to_string() }));
        self.report_focus(true);
        self.set_review_title(tx);
    }

    /// Back to the list of reviews.
    pub fn leave_review(&mut self, tx: &mut Tx) {
        if let Some(id) = self.review.id().map(str::to_string) {
            self.send(rmsg(ReviewClientMsg::Close { id }));
        }
        let r = &mut self.review;
        r.current = None;
        r.files = None;
        r.file = None;
        r.compose = None;
        r.shown = None;
        r.diff.set_files(Vec::new());
        self.send(rmsg(ReviewClientMsg::List));
        self.report_focus(true);
        self.set_review_title(tx);
    }

    /// Shows `path` (relative to the code) in the centre.
    pub fn show_file(&mut self, path: &str, tx: &mut Tx) {
        if self.review.file.as_deref() != Some(path) {
            self.review.file = Some(path.to_string());
            self.review.jump = None;
            if self
                .review
                .compose
                .as_ref()
                .is_some_and(|c| c.path != path && c.edit.text.trim().is_empty())
            {
                self.review.compose = None;
            }
            self.review.diff.set_selection(None);
            tx.scroll_to("review-files", 0.0, 0.0);
        }
        self.fetch_texts();
        self.review.rebuild();
        self.do_jump(tx);
    }

    fn fetch_texts(&mut self) {
        let Some(id) = self.review.id().map(str::to_string) else {
            return;
        };
        for (path, side) in self.review.wants() {
            self.review
                .texts
                .insert((path.clone(), side), Text::Loading);
            self.send(rmsg(ReviewClientMsg::File {
                id: id.clone(),
                path,
                side,
            }));
        }
    }

    pub fn set_mode(&mut self, mode: Mode, tx: &mut Tx) {
        self.review.mode = mode;
        if let Some(p) = self.review.file.clone() {
            self.show_file(&p, tx);
        }
    }

    /// Scrolls to the pending line once the view has it.
    fn do_jump(&mut self, tx: &mut Tx) {
        let Some(j) = self.review.jump else { return };
        if self.review.diff.files().is_empty() {
            return;
        }
        self.review
            .diff
            .scroll_to_line(0, LineRef::new(kside(j.side), j.line), tx);
        // Keep it until the whole file is drawn: rows move then.
        if self.review.shown.as_ref().is_some_and(|s| s.full) {
            self.review.jump = None;
        }
    }

    /// Goes to `path` at `line` of the open review: the diff when the
    /// line is in a hunk, else the whole head file.
    pub fn reveal_path(&mut self, path: &str, line: Option<u32>, tx: &mut Tx) {
        let rel = self.review.relative(path);
        if let Some(n) = line {
            let in_hunks = self.review.entry(&rel).is_some_and(|e| {
                e.hunks
                    .iter()
                    .any(|h| n >= h.new_start && n < h.new_start + h.new_lines.max(1))
            });
            if !in_hunks {
                self.review.mode = Mode::After;
            } else {
                self.review.mode = Mode::Diff;
            }
            self.review.jump = Some(Jump {
                side: rv::Side::New,
                line: n,
            });
        }
        self.show_file(&rel, tx);
    }

    /// An intent for this window (REVIEW-SPEC §7).
    pub(crate) fn review_intent(&mut self, intent: UiIntent, tx: &mut Tx) {
        let UiIntent::Reveal { repo, path, line } = intent else {
            return;
        };
        let matches = self
            .review
            .current
            .as_ref()
            .is_some_and(|r| ReviewUi::matches_repo(r, &repo));
        if matches && self.review.files.is_some() {
            self.reveal_path(&path, line, tx);
            self.raise = true;
            return;
        }
        let active = self
            .review
            .reviews
            .iter()
            .flatten()
            .filter(|r| r.state == ReviewState::Active)
            .find(|r| ReviewUi::matches_repo(r, &repo))
            .map(|r| r.id.clone());
        self.review.pending_reveal = Some((repo.clone(), path, line));
        match active {
            Some(id) if Some(id.as_str()) != self.review.id() => self.open_review(&id, tx),
            Some(_) => {}
            None if self.review.reviews.is_none() => {}
            None => {
                // No review of that repo: the picker, with it preselected.
                self.leave_review(tx);
                self.review.pending_reveal = None;
                self.review.picker.repo = TextEdit::new(&repo);
                self.send(rmsg(ReviewClientMsg::Inspect { repo }));
            }
        }
        self.raise = true;
    }

    // ------------------------------------------------------- comments

    /// Opens the comment box on `range` of the current file.
    pub fn start_comment(&mut self, range: LineRange, tx: &mut Tx) {
        let Some(path) = self.review.file.clone() else {
            return;
        };
        let mode = self.review.effective_mode();
        let side = match mode {
            Mode::Diff => pside(range.start.side),
            Mode::Before => rv::Side::Old,
            Mode::After => rv::Side::New,
        };
        // Both ends on one side: a range crossing sides keeps the start's.
        let (a, b) = if range.end.side == range.start.side || mode != Mode::Diff {
            (range.start.line, range.end.line)
        } else {
            (range.start.line, range.start.line)
        };
        let (start, end) = (a.min(b), a.max(b));
        let quote = self.review.diff.selected_text().unwrap_or_default();
        let kind = self
            .review
            .compose
            .as_ref()
            .map(|c| c.kind)
            .unwrap_or(CommentKind::Ask);
        let keep = self
            .review
            .compose
            .take()
            .filter(|c| c.id.is_none())
            .map(|c| c.edit)
            .unwrap_or_else(|| TextEdit::new(""));
        self.review.compose = Some(Compose {
            path,
            side,
            start,
            end,
            quote,
            kind,
            edit: keep,
            id: None,
            sent: false,
        });
        self.review.annotate();
        tx.focus("review-compose", true);
    }

    /// The comment box on the selected lines (`c`).
    pub fn comment_on_selection(&mut self, tx: &mut Tx) {
        if let Some(sel) = self.review.diff.selection() {
            self.start_comment(sel, tx);
        }
    }

    pub fn edit_comment(&mut self, id: &str, tx: &mut Tx) {
        let Some(c) = self.review.comment(id).cloned() else {
            return;
        };
        if self.review.file.as_deref() != Some(c.path.as_str()) {
            self.show_file(&c.path, tx);
        }
        self.review.compose = Some(Compose {
            path: c.path.clone(),
            side: c.side,
            start: c.line_start,
            end: c.line_end,
            quote: c.quote.clone(),
            kind: c.kind,
            edit: TextEdit::new(&c.body),
            id: Some(c.id.clone()),
            sent: c.thread_id.is_some(),
        });
        self.review.annotate();
        tx.focus("review-compose", true);
    }

    pub fn cancel_comment(&mut self) {
        self.review.compose = None;
        self.review.annotate();
    }

    /// Saves the comment box: a draft (or a Note), or `send` an Ask now.
    pub fn save_comment(&mut self, send: bool) {
        let Some(id) = self.review.id().map(str::to_string) else {
            return;
        };
        let Some(c) = &self.review.compose else {
            return;
        };
        if c.edit.text.trim().is_empty() {
            return;
        }
        // The path as the file is named on its side.
        let path = match (self.review.entry(&c.path), c.id.is_some()) {
            (Some(e), false) => ReviewUi::side_path(e, c.side).unwrap_or_else(|| c.path.clone()),
            _ => c.path.clone(),
        };
        let draft = CommentDraft {
            id: c.id.clone(),
            kind: if send { CommentKind::Ask } else { c.kind },
            path,
            side: c.side,
            line_start: c.start,
            line_end: c.end,
            quote: c.quote.clone(),
            body: c.edit.text.trim().to_string(),
            send: send && !c.sent,
        };
        self.send(rmsg(ReviewClientMsg::Comment { id, draft }));
        self.review.compose = None;
        self.review.diff.set_selection(None);
        self.review.annotate();
    }

    pub fn delete_comment(&mut self, comment: &str) {
        let Some(id) = self.review.id().map(str::to_string) else {
            return;
        };
        self.send(rmsg(ReviewClientMsg::Delete {
            id,
            comment: comment.to_string(),
        }));
    }

    /// A Note becomes an Ask draft.
    pub fn ask_instead(&mut self, comment: &str) {
        let Some(id) = self.review.id().map(str::to_string) else {
            return;
        };
        let Some(c) = self.review.comment(comment).cloned() else {
            return;
        };
        self.send(rmsg(ReviewClientMsg::Comment {
            id,
            draft: CommentDraft {
                id: Some(c.id),
                kind: CommentKind::Ask,
                path: c.path,
                side: c.side,
                line_start: c.line_start,
                line_end: c.line_end,
                quote: c.quote,
                body: c.body,
                send: false,
            },
        }));
    }

    /// Sends `comments` (all drafts when empty): each becomes a branch.
    pub fn send_drafts(&mut self, comments: Vec<String>) {
        let Some(id) = self.review.id().map(str::to_string) else {
            return;
        };
        if comments.is_empty()
            && self
                .review
                .current
                .as_ref()
                .is_none_or(|r| r.drafts().next().is_none())
        {
            return;
        }
        self.send(rmsg(ReviewClientMsg::Send { id, comments }));
    }

    /// A card was clicked: its branch in the chat window.
    pub fn focus_thread(&mut self, thread: &str) {
        self.send(ClientMsg::Intent {
            intent: UiIntent::FocusThread {
                thread: thread.to_string(),
            },
        });
    }

    /// Jumps to a comment's file and line.
    pub fn go_to_comment(&mut self, comment: &str, tx: &mut Tx) {
        let Some(c) = self.review.comment(comment).cloned() else {
            return;
        };
        self.review.comment_at = Some(c.id.clone());
        let file = self
            .review
            .files
            .iter()
            .flatten()
            .find(|f| f.path == c.path || f.old_path.as_deref() == Some(c.path.as_str()))
            .map(|f| f.path.clone())
            .unwrap_or(c.path.clone());
        if c.side == rv::Side::Old && self.review.mode == Mode::After {
            self.review.mode = Mode::Diff;
        }
        if c.side == rv::Side::New && self.review.mode == Mode::Before {
            self.review.mode = Mode::Diff;
        }
        self.review.jump = Some(Jump {
            side: c.side,
            line: c.line_end,
        });
        self.show_file(&file, tx);
    }

    /// `]` / `[`: the next or previous comment, in file (tour) and line order.
    fn next_comment(&mut self, forward: bool, tx: &mut Tx) {
        let order: Vec<String> = self
            .review
            .ordered()
            .iter()
            .map(|f| f.path.clone())
            .collect();
        let Some(r) = &self.review.current else {
            return;
        };
        let mut cs: Vec<&Comment> = r
            .comments
            .iter()
            .filter(|c| c.state != CommentState::Outdated)
            .collect();
        let rank = |p: &str| order.iter().position(|o| o == p).unwrap_or(usize::MAX);
        cs.sort_by_key(|c| (rank(&c.path), c.path.clone(), c.line_start));
        if cs.is_empty() {
            return;
        }
        let at = self
            .review
            .comment_at
            .as_ref()
            .and_then(|id| cs.iter().position(|c| &c.id == id));
        let i = match (at, forward) {
            (None, true) => 0,
            (None, false) => cs.len() - 1,
            (Some(i), true) => (i + 1) % cs.len(),
            (Some(i), false) => (i + cs.len() - 1) % cs.len(),
        };
        let id = cs[i].id.clone();
        self.go_to_comment(&id, tx);
    }

    /// `n` / `p`: the next or previous file of the tour order.
    fn next_file(&mut self, forward: bool, tx: &mut Tx) {
        let order: Vec<String> = self
            .review
            .ordered()
            .iter()
            .map(|f| f.path.clone())
            .collect();
        if order.is_empty() {
            return;
        }
        let at = self
            .review
            .file
            .as_ref()
            .and_then(|p| order.iter().position(|o| o == p));
        let i = match (at, forward) {
            (None, _) => 0,
            (Some(i), true) => (i + 1).min(order.len() - 1),
            (Some(i), false) => i.saturating_sub(1),
        };
        let p = order[i].clone();
        self.show_file(&p, tx);
    }

    pub fn toggle_viewed(&mut self, path: &str) {
        let Some(id) = self.review.id().map(str::to_string) else {
            return;
        };
        let viewed = !self.review.viewed(path);
        self.send(rmsg(ReviewClientMsg::MarkViewed {
            id,
            path: path.to_string(),
            viewed,
        }));
    }

    // ------------------------------------------------------- the rest

    pub fn refresh_review(&mut self) {
        if let Some(id) = self.review.id().map(str::to_string) {
            self.review.notice = None;
            self.send(rmsg(ReviewClientMsg::Refresh { id }));
        }
    }

    pub fn discard_dirty(&mut self) {
        if let Some(id) = self.review.id().map(str::to_string) {
            self.send(rmsg(ReviewClientMsg::Discard { id }));
            self.review.show_dirty = false;
        }
    }

    pub fn archive_review(&mut self, archive: bool, tx: &mut Tx) {
        let Some(id) = self.review.id().map(str::to_string) else {
            return;
        };
        self.send(rmsg(if archive {
            ReviewClientMsg::Archive { id }
        } else {
            ReviewClientMsg::Reopen { id }
        }));
        if archive {
            self.leave_review(tx);
        }
    }

    pub fn export_review(&mut self, target: ExportTarget) {
        let Some(id) = self.review.id().map(str::to_string) else {
            return;
        };
        let copy = target == ExportTarget::Markdown;
        let req = self.send(rmsg(ReviewClientMsg::Export { id, target }));
        if copy {
            self.review.copy_export = Some(req);
        }
        self.review.export_menu = false;
    }

    /// The host the editor reaches the daemon's files on, when it's
    /// another machine (§9.1).
    pub fn ssh_host(&self) -> Option<String> {
        if let Some(r) = &self.remote {
            return Some(r.host.clone());
        }
        let addr = self.review.addr.as_deref()?;
        let host = match addr.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => h,
            _ => addr,
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let local = matches!(host, "" | "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
            || host.starts_with("127.");
        (!local).then(|| host.to_string())
    }

    /// Opens `rel` (the worktree for `None`) at `line` in the editor.
    pub fn open_in_editor(&mut self, rel: Option<&str>, line: Option<u32>) {
        let Some(path) = self.review.abs(rel) else {
            return;
        };
        let argv = self
            .review
            .editor
            .command(&path, line, self.ssh_host().as_deref());
        if let Err(e) = editor::spawn(&argv) {
            self.review.notice = Some(format!("Couldn't open the editor: {e}"));
        }
    }

    /// The current file at the selection or the first line of its view.
    fn editor_here(&mut self) {
        let Some(p) = self.review.file.clone() else {
            self.open_in_editor(None, None);
            return;
        };
        let line = self
            .review
            .diff
            .selection()
            .filter(|s| s.start.side == kd::Side::New)
            .map(|s| s.start.line)
            .or_else(|| {
                self.review
                    .entry(&p)
                    .and_then(|e| e.hunks.first())
                    .map(|h| h.new_start.max(1))
            });
        self.open_in_editor(Some(&p), line);
    }

    // ------------------------------------------------------- finder

    pub fn open_finder(&mut self, tx: &mut Tx) {
        if self.review.current.is_none() {
            return;
        }
        self.review.finder = Some(Finder::default());
        tx.focus("review-finder", true);
        self.finder_query();
    }

    /// Asks for the finder's matches when its text changed (from `poll`:
    /// text fields have no change hook, so typing wakes the clock).
    pub fn finder_query(&mut self) -> bool {
        let Some(id) = self.review.id().map(str::to_string) else {
            return false;
        };
        let Some(f) = &mut self.review.finder else {
            return false;
        };
        if f.sent.as_deref() == Some(f.edit.text.as_str()) {
            return false;
        }
        let query = f.edit.text.clone();
        f.sent = Some(query.clone());
        self.send(rmsg(ReviewClientMsg::FindFile { id, query }));
        true
    }

    pub fn finder_pick(&mut self, path: Option<String>, tx: &mut Tx) {
        let p = path.or_else(|| self.review.finder.as_ref()?.paths.first().cloned());
        self.review.finder = None;
        if let Some(p) = p {
            self.show_file(&p, tx);
        }
    }

    // ------------------------------------------------------- picker

    pub fn inspect_repo(&mut self) {
        let repo = self.review.picker.repo.text.trim().to_string();
        if !repo.is_empty() {
            self.review.picker.info = None;
            self.send(rmsg(ReviewClientMsg::Inspect { repo }));
        }
    }

    pub fn create_review(&mut self) {
        let p = &self.review.picker;
        let repo = p.repo.text.trim().to_string();
        if repo.is_empty() || p.creating.is_some() {
            return;
        }
        let source = Source {
            kind: p.kind,
            source_ref: p.source.text.trim().to_string(),
            target_ref: p.target.text.trim().to_string(),
            pr_url: (p.kind == SourceKind::PrUrl).then(|| p.pr.text.trim().to_string()),
            remote: String::new(),
        };
        let msg = ReviewClientMsg::Create {
            repo,
            source,
            context: p.context.text.trim().to_string(),
            agent: AgentChoice {
                backend: p.backend.clone(),
                model: None,
                effort: None,
            },
        };
        let req = self.send(rmsg(msg));
        self.review.picker.creating = Some(req);
        self.review.picker.error = None;
    }

    /// Recent working directories of chat threads: repos to review.
    pub fn repo_candidates(&self) -> Vec<String> {
        let mut ts: Vec<&burrow_protocol::Thread> = self
            .model
            .threads()
            .filter(|t| t.parent_id.is_none())
            .collect();
        ts.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        let mut out: Vec<String> = Vec::new();
        for t in ts {
            if !t.cwd.is_empty() && !out.contains(&t.cwd) {
                out.push(t.cwd.clone());
            }
            if out.len() >= 6 {
                break;
            }
        }
        out
    }

    // ------------------------------------------------------- keys

    /// The review window's keys (§8.4). Called before anything else.
    pub fn review_key(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        use rune::Key;
        if !self.review.on {
            return false;
        }
        if self.review.finder.is_some() {
            if ev.key == Key::Escape {
                self.review.finder = None;
                return true;
            }
            // The field takes the key; the query follows (see `finder_query`).
            tx.wake_after(std::time::Duration::from_millis(60));
        }
        let typing = tx.focused().is_some();
        if ev.key == Key::Enter && (ev.mods.cmd || ev.mods.ctrl) {
            if self.review.compose.is_some() && typing {
                self.save_comment(false);
            }
            self.send_drafts(Vec::new());
            return true;
        }
        if typing {
            if ev.key == Key::Escape && self.review.compose.is_some() {
                self.cancel_comment();
                return true;
            }
            return false;
        }
        if self.review.current.is_none() {
            return false;
        }
        if ev.is_command('p') {
            self.open_finder(tx);
            return true;
        }
        if ev.key == Key::Escape && self.review.compose.is_some() {
            self.cancel_comment();
            return true;
        }
        if let Key::Text(t) = &ev.key
            && !ev.mods.cmd
            && !ev.mods.ctrl
            && !ev.mods.alt
        {
            match t.as_str() {
                "n" => self.next_file(true, tx),
                "p" => self.next_file(false, tx),
                "]" => self.next_comment(true, tx),
                "[" => self.next_comment(false, tx),
                "v" => {
                    if let Some(p) = self.review.file.clone() {
                        self.toggle_viewed(&p);
                    }
                }
                "c" => self.comment_on_selection(tx),
                "1" => self.set_mode(Mode::Before, tx),
                "2" => self.set_mode(Mode::After, tx),
                "3" => self.set_mode(Mode::Diff, tx),
                "e" => self.editor_here(),
                "j" | "k" => return self.review.diff.key(ev, tx),
                _ => return false,
            }
            return true;
        }
        self.review.diff.key(ev, tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> DiffFile {
        DiffFile {
            path: path.into(),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            binary: false,
            too_large: false,
            blob_sha: String::new(),
            hunks: vec![rv::Hunk {
                old_start: 1,
                old_lines: 2,
                new_start: 1,
                new_lines: 2,
                header: String::new(),
                lines: vec![
                    rv::DiffLine {
                        kind: rv::LineKind::Context,
                        old: Some(1),
                        new: Some(1),
                        text: "a".into(),
                    },
                    rv::DiffLine {
                        kind: rv::LineKind::Del,
                        old: Some(2),
                        new: None,
                        text: "b".into(),
                    },
                    rv::DiffLine {
                        kind: rv::LineKind::Add,
                        old: None,
                        new: Some(2),
                        text: "B".into(),
                    },
                ],
            }],
        }
    }

    #[test]
    fn hunks_and_whole_files_parse() {
        let f = ReviewUi::from_hunks(&file("x.rs")).unwrap();
        assert_eq!(f.hunks.len(), 1);
        assert_eq!(f.hunks[0].lines.len(), 3);
        let w = ReviewUi::whole("x.rs", "1\n2\n3\n").unwrap();
        assert_eq!(w.hunks[0].lines.len(), 3);
    }

    #[test]
    fn tour_order_then_the_rest() {
        let mut ui = ReviewUi {
            files: Some(vec![file("a"), file("b"), file("c")]),
            ..Default::default()
        };
        let mut r: Review = serde_json::from_value(serde_json::json!({
            "id": "r", "title": "t", "repo_path": "/repo", "source_kind": "branches",
            "source_ref": "f", "target_ref": "main", "remote": "", "head_sha": "h",
            "merge_base_sha": "m", "scratch_path": "/s", "root_thread_id": "t1",
            "state": "active", "created_at": 0, "updated_at": 0, "code_path": "/wt"
        }))
        .unwrap();
        r.tour = Some(vec![rv::TourStop {
            path: "c".into(),
            note: "start".into(),
        }]);
        ui.current = Some(r);
        let order: Vec<&str> = ui.ordered().iter().map(|f| f.path.as_str()).collect();
        assert_eq!(order, ["c", "a", "b"]);
        assert_eq!(ui.tour_note("c"), Some("start"));
        assert_eq!(ui.relative("/wt/src/x.rs"), "src/x.rs");
        assert_eq!(ui.relative("/repo/y.rs"), "y.rs");
        assert_eq!(ui.relative("z.rs"), "z.rs");
        assert!(ReviewUi::matches_repo(
            ui.current.as_ref().unwrap(),
            "/repo"
        ));
        assert!(!ReviewUi::matches_repo(
            ui.current.as_ref().unwrap(),
            "/rep"
        ));
        ui.file = Some("a".into());
        assert_eq!(ui.changed_ranges(rv::Side::New), [(2, 2)]);
    }
}
