//! Burrow Review, the daemon side (docs/REVIEW-SPEC.md §5): reviews of a
//! diff in their own `review.db`, the git worktree each PR is read in, the
//! root thread with its digest, Ask branches, and the export.
//!
//! Behind the `review` cargo feature. The core knows only
//! `ClientMsg::Review` (routed to [`Reviews::handle`]), the tree sandbox it
//! applies to every process of a review tree, and the bus, which this
//! module hears turns end through [`Daemon::on_turn_end`].

pub mod diff;
pub mod git;
pub mod prompts;
pub mod store;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use burrow_protocol::review::{
    self as rv, AgentChoice, Comment, CommentDraft, CommentKind, CommentState, DiffFile,
    ExportTarget, RepoInfo, Review, ReviewClientMsg, ReviewServerMsg, ReviewState, Side, Source,
    SourceKind,
};
use burrow_protocol::{
    ErrorCode, Message, MessageKind, Role, ServerEvent, ThreadId, ThreadState, UiIntent, backends,
};

use crate::core::{ApiError, ApiResult, Daemon, NewOptions, Sandbox, Subscriptions, now_ms};
use store::{ReviewStore, StoredComment};

/// Largest file the window gets as text.
const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Untracked files an uncommitted review shows at most.
const MAX_UNTRACKED: usize = 500;
/// Lines of context around an Ask outside the diff (§6.2).
const ASK_CONTEXT: u32 = 20;

/// Requests that run off the connection's loop (git, file reads).
pub fn is_slow(m: &ReviewClientMsg) -> bool {
    !matches!(
        m,
        ReviewClientMsg::Open { .. } | ReviewClientMsg::Close { .. }
    )
}

/// Every file at a head: (head, paths).
type HeadFiles = (String, Arc<Vec<String>>);

pub struct Reviews {
    /// `<data dir>/reviews`: one folder per review (worktree, scratch).
    dir: PathBuf,
    store: Mutex<ReviewStore>,
    /// One at a time per review for what changes it.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Root thread (= tree id) → review.
    by_tree: Mutex<HashMap<ThreadId, String>>,
    /// Worktree files that differ from the head, by review (R6).
    dirty: Mutex<HashMap<String, Vec<String>>>,
    /// Every file at head, by review: (head, paths).
    files: Mutex<HashMap<String, HeadFiles>>,
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::BadRequest, msg)
}

fn not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "review not found")
}

fn internal(e: anyhow::Error) -> ApiError {
    ApiError::new(ErrorCode::Internal, format!("{e:#}"))
}

/// A path inside the code, as the window sends it: relative, no `..`.
fn safe_rel(path: &str) -> ApiResult<&str> {
    let p = Path::new(path);
    if path.is_empty()
        || p.is_absolute()
        || p.components().any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(bad(format!("bad path {path:?}")));
    }
    Ok(path)
}

fn review_msg(r: Review) -> ServerEvent {
    ServerEvent::Review(ReviewServerMsg::Review { review: r })
}

/// Fuzzy subsequence score of `path` for `query` (higher is better).
fn fuzzy(path: &str, query: &str) -> Option<i64> {
    let q: Vec<char> = query
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if q.is_empty() {
        return Some(0);
    }
    let p: Vec<char> = path.to_lowercase().chars().collect();
    let name_start = path
        .rfind('/')
        .map(|i| path[..i + 1].chars().count())
        .unwrap_or(0);
    // Greedy from each place the first character occurs; the best wins.
    let mut best: Option<i64> = None;
    for start in (0..p.len()).filter(|&i| p[i] == q[0]) {
        let mut score = 0i64;
        let mut pi = start;
        let mut last: Option<usize> = None;
        let mut ok = true;
        for &qc in &q {
            let Some(found) = (pi..p.len()).find(|&i| p[i] == qc) else {
                ok = false;
                break;
            };
            score += 10;
            if last.is_some_and(|l| l + 1 == found) {
                score += 15;
            }
            if found == 0 || matches!(p[found - 1], '/' | '_' | '-' | '.') {
                score += 10;
            }
            if found >= name_start {
                score += 5;
            }
            last = Some(found);
            pi = found + 1;
        }
        if !ok {
            break;
        }
        best = best.max(Some(score));
    }
    best.map(|s| s * 1000 - p.len() as i64)
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// The assistant text of turn `turn` of a transcript, in order.
fn turn_texts(msgs: &[Message], turn: u32) -> Vec<&Message> {
    msgs.iter()
        .filter(|m| m.turn == turn && m.role == Role::Assistant && m.kind == MessageKind::Text)
        .collect()
}

fn last_turn(msgs: &[Message]) -> Option<u32> {
    msgs.iter()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.turn)
        .max()
}

impl Reviews {
    /// Opens `review.db`, restores the sandboxes of active reviews, and
    /// starts listening for turns that end.
    pub fn start(d: &Daemon) -> anyhow::Result<Arc<Self>> {
        let data = d.data_dir();
        let dir = data.join("reviews");
        std::fs::create_dir_all(&dir)?;
        let store = ReviewStore::open(&data.join("review.db")).context("open review.db")?;
        let rows = store.reviews()?;
        let me = Arc::new(Reviews {
            dir,
            store: Mutex::new(store),
            locks: Mutex::new(HashMap::new()),
            by_tree: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
        });
        for row in rows {
            let r = row.review;
            if r.root_thread_id.is_empty() {
                continue;
            }
            me.by_tree
                .lock()
                .unwrap()
                .insert(r.root_thread_id.clone(), r.id.clone());
            d.set_sandbox(&r.root_thread_id, Self::sandbox_of(&r));
        }
        let (weak, wd) = (Arc::downgrade(&me), d.downgrade());
        d.on_turn_end(move |thread| {
            let (Some(me), Some(d)) = (weak.upgrade(), wd.upgrade()) else {
                return;
            };
            let Ok(rt) = tokio::runtime::Handle::try_current() else {
                return;
            };
            let thread = thread.to_string();
            rt.spawn(async move {
                if let Err(e) = me.on_turn_end(&d, &thread).await {
                    tracing::warn!(thread = %thread, "review turn end: {e:#}");
                }
            });
        });
        Ok(me)
    }

    /// What a review's agents may write (R6, §5.3).
    fn sandbox_of(r: &Review) -> Sandbox {
        Sandbox {
            deny_write: vec![PathBuf::from(&r.code_path)],
            add_dirs: vec![PathBuf::from(&r.scratch_path), PathBuf::from(&r.code_path)],
        }
    }

    fn lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    fn row(&self, id: &str) -> ApiResult<store::Row_> {
        self.store
            .lock()
            .unwrap()
            .review(id)
            .map_err(internal)?
            .ok_or_else(not_found)
    }

    /// A review's full state.
    fn full(&self, id: &str) -> ApiResult<Review> {
        let st = self.store.lock().unwrap();
        let mut r = st
            .review(id)
            .map_err(internal)?
            .ok_or_else(not_found)?
            .review;
        r.comments = st
            .comments(id)
            .map_err(internal)?
            .into_iter()
            .map(|c| c.comment)
            .collect();
        r.viewed = st.views(id).map_err(internal)?;
        drop(st);
        r.dirty = self
            .dirty
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_default();
        Ok(r)
    }

    fn put(&self, r: &Review, fetch_ref: &str) -> ApiResult<()> {
        self.store
            .lock()
            .unwrap()
            .put_review(r, fetch_ref)
            .map_err(internal)
    }

    fn announce(&self, d: &Daemon, id: &str) {
        match self.full(id) {
            Ok(r) => d.broadcast(review_msg(r)),
            Err(e) => tracing::debug!("review {id}: {}", e.message),
        }
    }

    /// Whether a window showing review `id` shows `repo` (its repo, its
    /// worktree or its scratch dir, or a folder in them).
    pub fn matches_repo(&self, id: &str, repo: &str) -> bool {
        let Ok(Some(row)) = self.store.lock().unwrap().review(id) else {
            return false;
        };
        let r = row.review;
        let repo = Path::new(repo);
        [
            Some(&r.repo_path),
            r.worktree_path.as_ref(),
            Some(&r.scratch_path),
        ]
        .into_iter()
        .flatten()
        .any(|p| repo.starts_with(p))
    }

    // ------------------------------------------------------------ requests

    pub async fn handle(
        &self,
        d: &Daemon,
        m: ReviewClientMsg,
        req: Option<u64>,
        subs: &mut Subscriptions,
    ) -> ApiResult<Vec<ServerEvent>> {
        let ack = |thread: Option<ThreadId>| ServerEvent::Ack { req, thread };
        let rmsg = |m: ReviewServerMsg| ServerEvent::Review(m);
        Ok(match m {
            ReviewClientMsg::List => {
                let reviews = self
                    .store
                    .lock()
                    .unwrap()
                    .reviews()
                    .map_err(internal)?
                    .into_iter()
                    .map(|r| r.review)
                    .collect();
                vec![rmsg(ReviewServerMsg::Reviews { reviews }), ack(None)]
            }
            ReviewClientMsg::Inspect { repo } => {
                let info = self.inspect(&repo).await?;
                vec![rmsg(ReviewServerMsg::RepoInfo { info }), ack(None)]
            }
            ReviewClientMsg::Create {
                repo,
                source,
                context,
                agent,
            } => {
                let r = self.create(d, &repo, source, context, agent).await?;
                let root = r.root_thread_id.clone();
                vec![review_msg(r), ack(Some(root))]
            }
            ReviewClientMsg::Open { id } => {
                let r = self.full(&id)?;
                subs.open_review(&id, true);
                // The integrity check runs on window open (§5.2), off this
                // loop; a change goes out to the windows that have it open.
                if r.worktree_path.is_some() {
                    let (me, d2) = (self.self_arc(d), d.clone());
                    if let Some(me) = me {
                        tokio::spawn(async move { me.check(&d2, &id).await });
                    }
                }
                vec![review_msg(r), ack(None)]
            }
            ReviewClientMsg::Close { id } => {
                subs.open_review(&id, false);
                vec![ack(None)]
            }
            ReviewClientMsg::Refresh { id } => {
                self.refresh(d, &id).await?;
                vec![ack(None)]
            }
            ReviewClientMsg::Diff { id } => {
                let r = self.full(&id)?;
                let files = self.diff(&r).await.map_err(internal)?;
                vec![rmsg(ReviewServerMsg::DiffSummary { id, files }), ack(None)]
            }
            ReviewClientMsg::File { id, path, side } => {
                let r = self.full(&id)?;
                let (text, binary) = self.file_text(&r, safe_rel(&path)?, side).await?;
                vec![
                    rmsg(ReviewServerMsg::FileText {
                        id,
                        path,
                        side,
                        text,
                        binary,
                    }),
                    ack(None),
                ]
            }
            ReviewClientMsg::FindFile { id, query } => {
                let r = self.full(&id)?;
                let paths = self.find(&r, &query).await?;
                vec![rmsg(ReviewServerMsg::Paths { id, query, paths }), ack(None)]
            }
            ReviewClientMsg::Comment { id, draft } => {
                let send = draft.send;
                let c = self.comment(&id, draft).await?;
                if send && c.kind == CommentKind::Ask && c.thread_id.is_none() {
                    self.send(d, &id, vec![c.id.clone()]).await?;
                    vec![ack(None)]
                } else {
                    self.announce(d, &id);
                    vec![ack(c.thread_id)]
                }
            }
            ReviewClientMsg::Delete { id, comment } => {
                let lock = self.lock(&id);
                let _g = lock.lock().await;
                self.store
                    .lock()
                    .unwrap()
                    .delete_comment(&comment)
                    .map_err(internal)?;
                self.announce(d, &id);
                vec![ack(None)]
            }
            ReviewClientMsg::Send { id, comments } => {
                self.send(d, &id, comments).await?;
                vec![ack(None)]
            }
            ReviewClientMsg::MarkViewed { id, path, viewed } => {
                let r = self.full(&id)?;
                let blob = if viewed {
                    Some(self.blob_at_head(&r, safe_rel(&path)?).await)
                } else {
                    None
                };
                self.store
                    .lock()
                    .unwrap()
                    .set_view(&id, &path, blob.as_deref())
                    .map_err(internal)?;
                self.announce(d, &id);
                vec![ack(None)]
            }
            ReviewClientMsg::Discard { id } => {
                self.discard(d, &id).await?;
                vec![ack(None)]
            }
            ReviewClientMsg::Export { id, target } => {
                let done = self.export(d, &id, target).await?;
                let thread = match &done {
                    ReviewServerMsg::ExportDone { thread, .. } => thread.clone(),
                    _ => None,
                };
                vec![rmsg(done), ack(thread)]
            }
            ReviewClientMsg::Archive { id } => {
                self.archive(d, &id, true).await?;
                vec![ack(None)]
            }
            ReviewClientMsg::Reopen { id } => {
                self.archive(d, &id, false).await?;
                vec![ack(None)]
            }
        })
    }

    /// This module's `Arc`, for spawned work.
    fn self_arc(&self, d: &Daemon) -> Option<Arc<Self>> {
        d.reviews()
    }

    async fn inspect(&self, repo: &str) -> ApiResult<RepoInfo> {
        let dir = Path::new(repo);
        if !dir.is_absolute() || !dir.is_dir() {
            return Err(bad(format!("{repo} is not a directory")));
        }
        let top = git::toplevel(dir)
            .await
            .map_err(|e| bad(format!("{e:#}")))?;
        let remote = git::default_remote(&top).await;
        let dirty = git::run(&top, &["status", "--porcelain", "--untracked-files=normal"])
            .await
            .map(|o| o.ok && !o.stdout.is_empty())
            .unwrap_or(false);
        Ok(RepoInfo {
            repo: top.to_string_lossy().into_owned(),
            current_branch: git::current_branch(&top).await,
            default_target: git::default_target(&top, remote.as_deref()).await,
            remotes: git::remotes(&top).await,
            dirty,
        })
    }

    // ------------------------------------------------------------ create

    async fn create(
        &self,
        d: &Daemon,
        repo: &str,
        source: Source,
        context: String,
        agent: AgentChoice,
    ) -> ApiResult<Review> {
        let dir = Path::new(repo);
        if !dir.is_absolute() || !dir.is_dir() {
            return Err(bad(format!("{repo} is not a directory")));
        }
        let repo = git::toplevel(dir)
            .await
            .map_err(|e| bad(format!("{e:#}")))?;
        let id = ulid::Ulid::new().to_string();
        let rdir = self.dir.join(&id);
        let scratch = rdir.join("scratch");
        std::fs::create_dir_all(&scratch).map_err(|e| internal(e.into()))?;
        let scratch = std::fs::canonicalize(&scratch).map_err(|e| internal(e.into()))?;
        let res = self
            .create_in(d, &id, &repo, &rdir, &scratch, source, context, agent)
            .await;
        if res.is_err() {
            if rdir.join("worktree").exists() {
                git::remove_worktree(&repo, &rdir.join("worktree"))
                    .await
                    .ok();
            }
            std::fs::remove_dir_all(&rdir).ok();
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_in(
        &self,
        d: &Daemon,
        id: &str,
        repo: &Path,
        rdir: &Path,
        scratch: &Path,
        source: Source,
        context: String,
        agent: AgentChoice,
    ) -> ApiResult<Review> {
        let user = |e: anyhow::Error| bad(format!("{e:#}"));
        let remote = if source.remote.trim().is_empty() {
            git::default_remote(repo).await
        } else {
            Some(source.remote.trim().to_string())
        };
        let head_ref = format!("refs/burrow/review/{id}/head");
        let target_ref_priv = format!("refs/burrow/review/{id}/target");
        let (src, tgt, fetch_ref, head, base, worktree, pr_url) = match source.kind {
            SourceKind::Uncommitted => {
                let head = git::commit(repo, "HEAD")
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| bad("the repository has no commit yet"))?;
                let branch = git::current_branch(repo).await;
                let src = if branch.is_empty() {
                    "HEAD".into()
                } else {
                    branch
                };
                (
                    src,
                    "HEAD".to_string(),
                    String::new(),
                    head.clone(),
                    head,
                    None,
                    None,
                )
            }
            SourceKind::Branches | SourceKind::PrUrl => {
                let mut pr_url = None;
                let (src, fetch_ref, url_target) = if source.kind == SourceKind::PrUrl {
                    let url = source.pr_url.clone().unwrap_or_default();
                    let pr = rv::parse_pr_url(&url)
                        .ok_or_else(|| bad("not a GitHub or Bitbucket pull request URL"))?;
                    pr_url = Some(url.trim().to_string());
                    let given =
                        Some(source.source_ref.trim().to_string()).filter(|s| !s.is_empty());
                    let fetch = given
                        .clone()
                        .or_else(|| pr.head_ref())
                        .or(pr.source.clone());
                    let fetch = fetch.ok_or_else(|| {
                        bad("this URL doesn't say which branch the PR is from: give the source branch")
                    })?;
                    let shown = given
                        .or(pr.source.clone())
                        .unwrap_or_else(|| format!("PR #{}", pr.number));
                    (shown, fetch, pr.target.clone())
                } else {
                    let mut s = source.source_ref.trim().to_string();
                    if s.is_empty() {
                        s = git::current_branch(repo).await;
                    }
                    if s.is_empty() {
                        return Err(bad("no source branch (HEAD is detached)"));
                    }
                    (s.clone(), s, None)
                };
                let mut tgt = source.target_ref.trim().to_string();
                if tgt.is_empty() {
                    tgt = match url_target {
                        Some(t) => t,
                        None => git::default_target(repo, remote.as_deref()).await,
                    };
                }
                let head = git::resolve_into(repo, remote.as_deref(), &fetch_ref, &head_ref)
                    .await
                    .map_err(user)?;
                let target = git::resolve_into(repo, remote.as_deref(), &tgt, &target_ref_priv)
                    .await
                    .map_err(user)?;
                let base = git::merge_base(repo, &target, &head).await.map_err(user)?;
                let wt = rdir.join("worktree");
                git::add_worktree(repo, &wt, &base, &head)
                    .await
                    .map_err(internal)?;
                let wt = std::fs::canonicalize(&wt).map_err(|e| internal(e.into()))?;
                (src, tgt, fetch_ref, head, base, Some(wt), pr_url)
            }
        };
        let repo_s = repo.to_string_lossy().into_owned();
        let title = context
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| {
                burrow_adapter::tool_summary::truncate_chars(l.trim_start_matches('#').trim(), 80)
            })
            .unwrap_or_else(|| match source.kind {
                SourceKind::Uncommitted => format!(
                    "Uncommitted changes in {}",
                    repo.file_name()
                        .map(|n| n.to_string_lossy())
                        .unwrap_or_default()
                ),
                _ => src.clone(),
            });
        let now = now_ms();
        let worktree_path = worktree.map(|w| w.to_string_lossy().into_owned());
        let mut r = Review {
            id: id.to_string(),
            title,
            code_path: worktree_path.clone().unwrap_or_else(|| repo_s.clone()),
            repo_path: repo_s,
            source_kind: source.kind,
            source_ref: src,
            target_ref: tgt,
            pr_url,
            remote: remote.clone().unwrap_or_default(),
            head_sha: head.clone(),
            merge_base_sha: base.clone(),
            worktree_path,
            scratch_path: scratch.to_string_lossy().into_owned(),
            context_text: context,
            root_thread_id: String::new(),
            tour: None,
            no_tour: false,
            state: ReviewState::Active,
            created_at: now,
            updated_at: now,
            comments: Vec::new(),
            viewed: Vec::new(),
            dirty: Vec::new(),
        };
        let files = self.diff(&r).await.map_err(internal)?;
        let log = if r.source_kind == SourceKind::Uncommitted {
            String::new()
        } else {
            let range = format!("{base}..{head}");
            git::run(
                repo,
                &["log", "--oneline", "--no-decorate", "-n", "50", &range],
            )
            .await
            .map(|o| o.text())
            .unwrap_or_default()
        };
        // The agent: as asked, else as for the last review.
        let (backend, model, effort) = {
            let st = self.store.lock().unwrap();
            let pick = |asked: Option<String>, key: &str| -> Option<String> {
                asked.or_else(|| st.meta(key)).filter(|v| !v.is_empty())
            };
            (
                pick(agent.backend.clone(), "last_backend"),
                agent.model.clone().or_else(|| st.meta("last_model")),
                agent.effort.clone().or_else(|| st.meta("last_effort")),
            )
        };
        // Codex can write anywhere under its cwd (workspace-write): it runs
        // in the scratch dir and reads the code from there (§5.3).
        let agent_cwd = if backend.as_deref() == Some(backends::CODEX) {
            r.scratch_path.clone()
        } else {
            r.code_path.clone()
        };
        let primer = prompts::primer(&r, &files, &log, &agent_cwd);
        self.put(&r, &fetch_ref)?;
        let root = d
            .new_session(
                &agent_cwd,
                &primer,
                &[],
                NewOptions {
                    backend: backend.clone(),
                    model: model.clone().filter(|m| !m.is_empty()),
                    effort: effort.clone().filter(|m| !m.is_empty()),
                    sandbox: Some(Self::sandbox_of(&r)),
                    ..Default::default()
                },
            )
            .await;
        let root = match root {
            Ok(id) => id,
            Err(e) => {
                // Not kept: nothing refers to it.
                let _ = self.store.lock().unwrap().delete_review(id);
                return Err(e);
            }
        };
        {
            let st = self.store.lock().unwrap();
            if let Some(t) = d.thread(&root) {
                let _ = st.set_meta("last_backend", &t.backend);
            }
            let _ = st.set_meta("last_model", model.as_deref().unwrap_or(""));
            let _ = st.set_meta("last_effort", effort.as_deref().unwrap_or(""));
        }
        let _ = d.set_title(&root, &format!("Review: {}", r.title));
        r.root_thread_id = root.clone();
        self.put(&r, &fetch_ref)?;
        self.by_tree
            .lock()
            .unwrap()
            .insert(root.clone(), id.to_string());
        // A digest that ended before the review knew its root.
        if d.thread(&root).is_some_and(|t| !t.state.is_busy())
            && let Some(me) = self.self_arc(d)
        {
            let (d2, root2) = (d.clone(), root.clone());
            tokio::spawn(async move { me.on_turn_end(&d2, &root2).await.ok() });
        }
        self.full(id)
    }

    // ------------------------------------------------------------ git views

    /// The diff the window shows: never the worktree's files, so stray
    /// writes can't leak in (§5.2). Uncommitted: HEAD against the working
    /// tree, untracked files included.
    async fn diff(&self, r: &Review) -> anyhow::Result<Vec<DiffFile>> {
        let repo = Path::new(&r.repo_path);
        let base_args = [
            "diff",
            "--find-renames",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ];
        if r.source_kind != SourceKind::Uncommitted {
            let mut args = base_args.to_vec();
            args.extend([r.merge_base_sha.as_str(), r.head_sha.as_str()]);
            let out = git::ok(repo, &args).await?;
            return Ok(diff::parse(&out.text()));
        }
        let mut args = base_args.to_vec();
        args.push("HEAD");
        let out = git::ok(repo, &args).await?;
        let mut files = diff::parse(&out.text());
        let untracked = git::split_z(
            &git::ok(repo, &["ls-files", "-z", "--others", "--exclude-standard"]).await?,
        );
        for path in untracked.into_iter().take(MAX_UNTRACKED) {
            let mut args = base_args.to_vec();
            args.extend(["--no-index", "--", "/dev/null", path.as_str()]);
            let out = git::run(repo, &args).await?;
            for mut f in diff::parse(&out.text()) {
                f.path = path.clone();
                f.old_path = None;
                f.status = rv::FileStatus::Added;
                files.push(f);
            }
        }
        for f in files.iter_mut() {
            if f.status != rv::FileStatus::Deleted {
                // The working tree side has no blob id in the diff.
                f.blob_sha = git::hash_object(repo, &f.path).await;
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// The commit (or, uncommitted, the working tree) a side reads.
    async fn file_bytes(
        &self,
        r: &Review,
        path: &str,
        side: Side,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let repo = Path::new(&r.repo_path);
        match (r.source_kind, side) {
            (SourceKind::Uncommitted, Side::New) => {
                let p = repo.join(path);
                Ok(std::fs::read(&p).ok())
            }
            (_, Side::Old) => git::show(repo, &r.merge_base_sha, path).await,
            (_, Side::New) => git::show(repo, &r.head_sha, path).await,
        }
    }

    async fn file_text(
        &self,
        r: &Review,
        path: &str,
        side: Side,
    ) -> ApiResult<(Option<String>, bool)> {
        let bytes = self.file_bytes(r, path, side).await.map_err(internal)?;
        Ok(match bytes {
            None => (None, false),
            Some(b) if b.len() > MAX_FILE_BYTES || is_binary(&b) => (None, true),
            Some(b) => (Some(String::from_utf8_lossy(&b).into_owned()), false),
        })
    }

    async fn text_of(&self, r: &Review, path: &str, side: Side) -> String {
        match self.file_text(r, path, side).await {
            Ok((Some(t), _)) => t,
            _ => String::new(),
        }
    }

    async fn blob_at_head(&self, r: &Review, path: &str) -> String {
        let repo = Path::new(&r.repo_path);
        if r.source_kind == SourceKind::Uncommitted {
            return git::hash_object(repo, path).await;
        }
        let spec = format!("{}:{path}", r.head_sha);
        match git::run(repo, &["rev-parse", "--verify", "--quiet", &spec]).await {
            Ok(o) if o.ok => o.line(),
            _ => String::new(),
        }
    }

    /// Every file at head.
    async fn all_files(&self, r: &Review) -> ApiResult<Arc<Vec<String>>> {
        let key = if r.source_kind == SourceKind::Uncommitted {
            // The working tree changes under us: no cache.
            String::new()
        } else {
            r.head_sha.clone()
        };
        if !key.is_empty()
            && let Some((h, f)) = self.files.lock().unwrap().get(&r.id)
            && *h == key
        {
            return Ok(f.clone());
        }
        let repo = Path::new(&r.repo_path);
        let out = if r.source_kind == SourceKind::Uncommitted {
            git::ok(
                repo,
                &[
                    "ls-files",
                    "-z",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                ],
            )
            .await
        } else {
            git::ok(repo, &["ls-tree", "-r", "-z", "--name-only", &r.head_sha]).await
        }
        .map_err(internal)?;
        let files = Arc::new(git::split_z(&out));
        if !key.is_empty() {
            self.files
                .lock()
                .unwrap()
                .insert(r.id.clone(), (key, files.clone()));
        }
        Ok(files)
    }

    async fn find(&self, r: &Review, query: &str) -> ApiResult<Vec<String>> {
        let files = self.all_files(r).await?;
        let mut scored: Vec<(i64, &String)> = files
            .iter()
            .filter_map(|p| fuzzy(p, query).map(|s| (s, p)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        Ok(scored
            .into_iter()
            .take(50)
            .map(|(_, p)| p.clone())
            .collect())
    }

    // ------------------------------------------------------------ comments

    async fn comment(&self, id: &str, draft: CommentDraft) -> ApiResult<Comment> {
        let lock = self.lock(id);
        let _g = lock.lock().await;
        let r = self.full(id)?;
        let path = safe_rel(&draft.path)?.to_string();
        if draft.line_start == 0 || draft.line_end < draft.line_start {
            return Err(bad("bad line range"));
        }
        if draft.body.trim().is_empty() {
            return Err(bad("empty comment"));
        }
        let text = self.text_of(&r, &path, draft.side).await;
        let anchor_text = diff::lines_of(&text, draft.line_start, draft.line_end)
            .map(|l| l.join("\n"))
            .unwrap_or_default();
        let anchor_sha = match draft.side {
            Side::Old => r.merge_base_sha.clone(),
            Side::New => r.head_sha.clone(),
        };
        let quote = if draft.quote.trim().is_empty() {
            anchor_text.clone()
        } else {
            draft.quote.clone()
        };
        let now = now_ms();
        let (c, anchor_text) = match &draft.id {
            Some(cid) => {
                let old = self
                    .store
                    .lock()
                    .unwrap()
                    .comment(cid)
                    .map_err(internal)?
                    .filter(|c| c.comment.review_id == id)
                    .ok_or_else(|| ApiError::new(ErrorCode::NotFound, "comment not found"))?;
                let mut c = old.comment;
                c.body = draft.body.clone();
                // A sent Ask keeps its kind and anchor: its branch was
                // asked about those lines.
                if c.thread_id.is_none() {
                    c.kind = draft.kind;
                    let moved = c.path != path
                        || c.side != draft.side
                        || c.line_start != draft.line_start
                        || c.line_end != draft.line_end;
                    if moved {
                        c.path = path;
                        c.side = draft.side;
                        c.line_start = draft.line_start;
                        c.line_end = draft.line_end;
                        c.anchor_sha = anchor_sha;
                        c.quote = quote;
                        if c.state == CommentState::Outdated {
                            c.state = CommentState::Draft;
                        }
                        c.updated_at = now;
                        (c, anchor_text)
                    } else {
                        c.updated_at = now;
                        (c, old.anchor_text)
                    }
                } else {
                    c.updated_at = now;
                    (c, old.anchor_text)
                }
            }
            None => (
                Comment {
                    id: ulid::Ulid::new().to_string(),
                    review_id: id.to_string(),
                    kind: draft.kind,
                    path,
                    side: draft.side,
                    line_start: draft.line_start,
                    line_end: draft.line_end,
                    anchor_sha,
                    quote,
                    body: draft.body.clone(),
                    state: CommentState::Draft,
                    thread_id: None,
                    summary: None,
                    was_sent: false,
                    created_at: now,
                    updated_at: now,
                },
                anchor_text,
            ),
        };
        self.store
            .lock()
            .unwrap()
            .put_comment(&c, &anchor_text)
            .map_err(internal)?;
        Ok(c)
    }

    /// The last text message of the root's digest turn (its first): Asks
    /// branch from there (§6.2). `None` while it runs.
    async fn digest_at(&self, d: &Daemon, root: &str) -> Option<String> {
        let msgs = d.transcript(root).await.ok()?;
        let first = msgs
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .map(|m| m.turn)
            .min()?;
        if d.thread(root).is_some_and(|t| t.state.is_busy()) && last_turn(&msgs) == Some(first) {
            return None;
        }
        turn_texts(&msgs, first)
            .into_iter()
            .rev()
            .find(|m| m.is_anchorable())
            .map(|m| m.uuid.clone())
    }

    async fn digest_text(&self, d: &Daemon, root: &str) -> Option<String> {
        let msgs = d.transcript(root).await.ok()?;
        let first = msgs
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .map(|m| m.turn)
            .min()?;
        let t: Vec<&str> = turn_texts(&msgs, first)
            .into_iter()
            .map(|m| m.markdown.as_str())
            .collect();
        Some(t.join("\n\n"))
    }

    /// Lines around an Ask: its diff hunk when it is in one, else ±20 lines.
    async fn ask_context(&self, r: &Review, c: &Comment, text: &str) -> Option<(u32, Vec<String>)> {
        if let Ok(files) = self.diff(r).await
            && let Some(f) = files.iter().find(|f| {
                f.path == c.path || (c.side == Side::Old && f.old_path.as_deref() == Some(&c.path))
            })
        {
            for h in &f.hunks {
                let (start, len) = match c.side {
                    Side::Old => (h.old_start, h.old_lines),
                    Side::New => (h.new_start, h.new_lines),
                };
                if c.line_start >= start && c.line_end < start + len.max(1) {
                    let lines = h
                        .lines
                        .iter()
                        .map(|l| {
                            let mark = match l.kind {
                                rv::LineKind::Add => '+',
                                rv::LineKind::Del => '-',
                                rv::LineKind::Context => ' ',
                            };
                            format!("{mark}{}", l.text)
                        })
                        .collect();
                    return Some((start, lines));
                }
            }
        }
        let all: Vec<&str> = text.lines().collect();
        let from = c.line_start.saturating_sub(ASK_CONTEXT).max(1);
        let to = (c.line_end + ASK_CONTEXT).min(all.len() as u32);
        (from <= to).then(|| {
            (
                from,
                all[from as usize - 1..to as usize]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            )
        })
    }

    /// Sends Asks as branches of the root (R9). Empty `ids`: every draft.
    async fn send(&self, d: &Daemon, id: &str, ids: Vec<String>) -> ApiResult<()> {
        let lock = self.lock(id);
        let _g = lock.lock().await;
        let r = self.full(id)?;
        if r.state != ReviewState::Active {
            return Err(bad("the review is archived"));
        }
        if r.root_thread_id.is_empty() {
            return Err(ApiError::new(
                ErrorCode::Busy,
                "the review has no thread yet",
            ));
        }
        let picked: Vec<Comment> = if ids.is_empty() {
            r.drafts().cloned().collect()
        } else {
            r.comments
                .iter()
                .filter(|c| ids.contains(&c.id) && c.thread_id.is_none())
                .cloned()
                .collect()
        };
        if picked.is_empty() {
            return Err(bad("nothing to send"));
        }
        let at = self.digest_at(d, &r.root_thread_id).await;
        let mut first_err = None;
        for mut c in picked {
            let text = self.text_of(&r, &c.path, c.side).await;
            let selected: Vec<String> = diff::lines_of(&text, c.line_start, c.line_end)
                .map(|l| l.into_iter().map(str::to_string).collect())
                .unwrap_or_else(|| c.quote.lines().map(str::to_string).collect());
            let context = self.ask_context(&r, &c, &text).await;
            let prompt = prompts::ask(&c, &selected, context);
            match d
                .checkpoint(&r.root_thread_id, at.as_deref(), &prompt, &[])
                .await
            {
                Ok(thread) => {
                    let title = format!(
                        "{} — {}",
                        prompts::loc(&c),
                        burrow_adapter::tool_summary::truncate_chars(
                            &c.body.split_whitespace().collect::<Vec<_>>().join(" "),
                            60
                        )
                    );
                    let _ = d.set_title(&thread, &title);
                    c.kind = CommentKind::Ask;
                    c.thread_id = Some(thread);
                    c.state = CommentState::Sent;
                    c.was_sent = true;
                    c.updated_at = now_ms();
                    let anchor = self
                        .store
                        .lock()
                        .unwrap()
                        .comment(&c.id)
                        .ok()
                        .flatten()
                        .map(|s| s.anchor_text)
                        .unwrap_or_default();
                    self.store
                        .lock()
                        .unwrap()
                        .put_comment(&c, &anchor)
                        .map_err(internal)?;
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        self.announce(d, id);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // ------------------------------------------------------------ turns

    /// A thread of a review tree finished a turn: the root's tour, an
    /// Ask's card, and the integrity check (§5.2, §6.1, §6.3).
    async fn on_turn_end(&self, d: &Daemon, thread: &str) -> anyhow::Result<()> {
        let Some(t) = d.thread(thread) else {
            return Ok(());
        };
        let Some(id) = self.by_tree.lock().unwrap().get(&t.tree_id).cloned() else {
            return Ok(());
        };
        let lock = self.lock(&id);
        let _g = lock.lock().await;
        let mut changed = false;
        if t.id == t.tree_id {
            let msgs = d.transcript(thread).await.unwrap_or_default();
            if let Some(turn) = last_turn(&msgs) {
                let text: Vec<&str> = turn_texts(&msgs, turn)
                    .into_iter()
                    .map(|m| m.markdown.as_str())
                    .collect();
                let row = self.row(&id).map_err(|e| anyhow::anyhow!(e.message))?;
                let mut r = row.review;
                match rv::parse_tour(&text.join("\n\n")) {
                    Some(tour) => {
                        r.tour = Some(tour);
                        r.no_tour = false;
                    }
                    None if r.tour.is_none() && t.state != ThreadState::Error => r.no_tour = true,
                    None => {}
                }
                r.updated_at = now_ms();
                self.put(&r, &row.fetch_ref)
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                changed = true;
            }
        } else {
            let found = self.store.lock().unwrap().comment_by_thread(thread)?;
            if let Some(StoredComment {
                mut comment,
                anchor_text,
            }) = found
            {
                let msgs = d.transcript(thread).await.unwrap_or_default();
                let first_line = last_turn(&msgs)
                    .and_then(|turn| turn_texts(&msgs, turn).into_iter().next())
                    .and_then(|m| m.markdown.lines().find(|l| !l.trim().is_empty()))
                    .map(str::to_string)
                    .or(t.last_answer_line.clone());
                if let Some(l) = first_line {
                    comment.summary = Some(prompts::summary(&l));
                }
                if comment.state != CommentState::Outdated {
                    comment.state = CommentState::Answered;
                }
                comment.updated_at = now_ms();
                self.store
                    .lock()
                    .unwrap()
                    .put_comment(&comment, &anchor_text)?;
                changed = true;
            }
        }
        drop(_g);
        let dirty_changed = self.check_quiet(&id).await;
        if changed || dirty_changed {
            self.announce(d, &id);
        }
        Ok(())
    }

    // ------------------------------------------------------------ integrity

    /// Runs the integrity check and tells the windows if it changed.
    async fn check(&self, d: &Daemon, id: &str) {
        if self.check_quiet(id).await {
            self.announce(d, id);
        }
    }

    /// Updates the dirty list (R6); whether it changed.
    async fn check_quiet(&self, id: &str) -> bool {
        let Ok(row) = self.row(id) else { return false };
        let r = row.review;
        let files = match (&r.worktree_path, r.state) {
            (Some(wt), ReviewState::Active) => git::dirty_files(Path::new(wt), &r.head_sha)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("review {id}: integrity check: {e:#}");
                    Vec::new()
                }),
            _ => Vec::new(),
        };
        let mut dirty = self.dirty.lock().unwrap();
        let old = dirty.get(id).cloned().unwrap_or_default();
        if old == files {
            return false;
        }
        if files.is_empty() {
            dirty.remove(id);
        } else {
            dirty.insert(id.to_string(), files);
        }
        true
    }

    async fn discard(&self, d: &Daemon, id: &str) -> ApiResult<()> {
        let lock = self.lock(id);
        let _g = lock.lock().await;
        let r = self.row(id)?.review;
        let wt = r
            .worktree_path
            .as_ref()
            .ok_or_else(|| bad("this review has no worktree"))?;
        git::set_pr_state(Path::new(wt), &r.merge_base_sha, &r.head_sha)
            .await
            .map_err(internal)?;
        drop(_g);
        self.check_quiet(id).await;
        self.announce(d, id);
        Ok(())
    }

    // ------------------------------------------------------------ refresh

    async fn refresh(&self, d: &Daemon, id: &str) -> ApiResult<()> {
        let lock = self.lock(id);
        let _g = lock.lock().await;
        let row = self.row(id)?;
        let mut r = row.review;
        if r.state != ReviewState::Active {
            return Err(bad("the review is archived"));
        }
        self.check_quiet(id).await;
        if self
            .dirty
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|f| !f.is_empty())
        {
            self.announce(d, id);
            return Err(ApiError::new(
                ErrorCode::Busy,
                "the worktree differs from the PR: show or discard the changes first",
            ));
        }
        let repo = PathBuf::from(&r.repo_path);
        let user = |e: anyhow::Error| bad(format!("{e:#}"));
        let old = r.clone();
        if r.source_kind == SourceKind::Uncommitted {
            let head = git::commit(&repo, "HEAD")
                .await
                .map_err(internal)?
                .ok_or_else(|| bad("the repository has no commit"))?;
            r.head_sha = head.clone();
            r.merge_base_sha = head;
        } else {
            let remote = Some(r.remote.as_str()).filter(|s| !s.is_empty());
            let head_ref = format!("refs/burrow/review/{id}/head");
            let target_ref = format!("refs/burrow/review/{id}/target");
            let head = git::resolve_into(&repo, remote, &row.fetch_ref, &head_ref)
                .await
                .map_err(user)?;
            let target = git::resolve_into(&repo, remote, &r.target_ref, &target_ref)
                .await
                .map_err(user)?;
            let base = git::merge_base(&repo, &target, &head).await.map_err(user)?;
            if head != r.head_sha || base != r.merge_base_sha {
                if let Some(wt) = &r.worktree_path {
                    git::set_pr_state(Path::new(wt), &base, &head)
                        .await
                        .map_err(internal)?;
                }
                r.head_sha = head;
                r.merge_base_sha = base;
            }
        }
        self.reanchor(&old, &r).await?;
        // Viewed marks hold while the file has the same content.
        let views = self.store.lock().unwrap().views(id).map_err(internal)?;
        for v in views {
            if self.blob_at_head(&r, &v.path).await != v.blob_sha {
                self.store
                    .lock()
                    .unwrap()
                    .set_view(id, &v.path, None)
                    .map_err(internal)?;
            }
        }
        r.updated_at = now_ms();
        self.put(&r, &row.fetch_ref)?;
        drop(_g);
        self.check_quiet(id).await;
        self.announce(d, id);
        Ok(())
    }

    /// Moves comments whose lines moved; marks outdated those whose lines
    /// changed (§4).
    async fn reanchor(&self, old: &Review, new: &Review) -> ApiResult<()> {
        let comments = self
            .store
            .lock()
            .unwrap()
            .comments(&new.id)
            .map_err(internal)?;
        let mut texts: HashMap<(String, Side), String> = HashMap::new();
        for StoredComment {
            mut comment,
            anchor_text,
        } in comments
        {
            if comment.state == CommentState::Outdated || anchor_text.is_empty() {
                continue;
            }
            let side_moved = match comment.side {
                Side::Old => old.merge_base_sha != new.merge_base_sha,
                Side::New => {
                    old.head_sha != new.head_sha || new.source_kind == SourceKind::Uncommitted
                }
            };
            if !side_moved {
                continue;
            }
            let key = (comment.path.clone(), comment.side);
            if !texts.contains_key(&key) {
                let t = self.text_of(new, &comment.path, comment.side).await;
                texts.insert(key.clone(), t);
            }
            let text = &texts[&key];
            let block: Vec<&str> = anchor_text.split('\n').collect();
            let here = diff::lines_of(text, comment.line_start, comment.line_end);
            let n = comment.line_end - comment.line_start;
            if here.as_deref() == Some(block.as_slice()) {
                // Unchanged in place.
            } else if let Some(at) = diff::find_block(text, &block, comment.line_start) {
                comment.line_start = at;
                comment.line_end = at + n;
            } else {
                comment.was_sent |= comment.thread_id.is_some();
                comment.state = CommentState::Outdated;
            }
            comment.anchor_sha = match comment.side {
                Side::Old => new.merge_base_sha.clone(),
                Side::New => new.head_sha.clone(),
            };
            comment.updated_at = now_ms();
            self.store
                .lock()
                .unwrap()
                .put_comment(&comment, &anchor_text)
                .map_err(internal)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ archive

    async fn archive(&self, d: &Daemon, id: &str, archive: bool) -> ApiResult<()> {
        let lock = self.lock(id);
        let _g = lock.lock().await;
        let row = self.row(id)?;
        let mut r = row.review;
        let repo = PathBuf::from(&r.repo_path);
        if archive {
            if r.state == ReviewState::Archived {
                return Ok(());
            }
            if let Some(wt) = r.worktree_path.take() {
                git::remove_worktree(&repo, Path::new(&wt))
                    .await
                    .map_err(internal)?;
            }
            r.state = ReviewState::Archived;
            self.dirty.lock().unwrap().remove(id);
        } else {
            if r.state == ReviewState::Active {
                return Ok(());
            }
            if r.source_kind != SourceKind::Uncommitted {
                let wt = self.dir.join(id).join("worktree");
                git::add_worktree(&repo, &wt, &r.merge_base_sha, &r.head_sha)
                    .await
                    .map_err(internal)?;
                let wt = std::fs::canonicalize(&wt).map_err(|e| internal(e.into()))?;
                r.worktree_path = Some(wt.to_string_lossy().into_owned());
            }
            r.state = ReviewState::Active;
        }
        r.code_path = r
            .worktree_path
            .clone()
            .unwrap_or_else(|| r.repo_path.clone());
        r.updated_at = now_ms();
        self.put(&r, &row.fetch_ref)?;
        if !r.root_thread_id.is_empty() {
            d.set_sandbox(&r.root_thread_id, Self::sandbox_of(&r));
        }
        drop(_g);
        self.announce(d, id);
        Ok(())
    }

    // ------------------------------------------------------------ export

    async fn export(
        &self,
        d: &Daemon,
        id: &str,
        target: ExportTarget,
    ) -> ApiResult<ReviewServerMsg> {
        let r = self.full(id)?;
        let digest = if r.root_thread_id.is_empty() {
            None
        } else {
            self.digest_text(d, &r.root_thread_id).await
        };
        let titles = |tid: &str| d.thread(tid).and_then(|t| t.title);
        let markdown = prompts::export(&r, digest.as_deref(), &titles);
        let (mut path, mut thread) = (None, None);
        match target {
            ExportTarget::Markdown => {}
            ExportTarget::File { path: p } => {
                let p = match p.filter(|p| !p.trim().is_empty()) {
                    Some(p) if Path::new(&p).is_absolute() => PathBuf::from(p),
                    Some(p) => return Err(bad(format!("{p} is not an absolute path"))),
                    None => self.dir.join(id).join("review.md"),
                };
                std::fs::write(&p, &markdown).map_err(|e| internal(e.into()))?;
                path = Some(p.to_string_lossy().into_owned());
            }
            ExportTarget::NewThread => {
                let t = d
                    .new_session(&r.repo_path, &markdown, &[], NewOptions::default())
                    .await?;
                d.route_intent(UiIntent::FocusThread { thread: t.clone() });
                thread = Some(t);
            }
        }
        Ok(ReviewServerMsg::ExportDone {
            id: id.to_string(),
            markdown,
            path,
            thread,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_prefers_names_and_runs() {
        let a = fuzzy("src/review/mod.rs", "review").unwrap();
        let b = fuzzy("src/rexvxiexw/mod.rs", "review").unwrap();
        assert!(a > b, "{a} {b}");
        let a = fuzzy("src/x/mod.rs", "mod").unwrap();
        let b = fuzzy("src/mod/x.rs", "mod").unwrap();
        assert!(a > b, "{a} {b}");
        let c = fuzzy("docs/a/b/c/server.md", "server").unwrap();
        let e = fuzzy("src/server.rs", "server").unwrap();
        assert!(e > c, "shorter path wins a tie");
        assert!(fuzzy("abc", "abd").is_none());
        assert!(safe_rel("../x").is_err());
        assert!(safe_rel("/etc/passwd").is_err());
        assert!(safe_rel("src/a.rs").is_ok());
    }
}
