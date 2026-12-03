//! Burrow Review (docs/REVIEW-SPEC.md, SPEC D18): wire types of the review
//! window. Behind the `review` cargo feature; the only hooks into the core
//! protocol are `ClientMsg::Review` and `ServerEvent::Review`.
//!
//! On the wire a review message is a core message of type `review` whose
//! `op` field names the review operation:
//! `{"type":"review","op":"diff","id":"01J…"}`.

use serde::{Deserialize, Serialize};

use crate::ThreadId;

pub type ReviewId = String;
pub type CommentId = String;

/// Fenced block language the digest's reading order comes in (§6.1).
pub const TOUR_FENCE: &str = "burrow-tour";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// The repo's own uncommitted changes (HEAD against the working tree).
    Uncommitted,
    /// A source branch against a target branch, from their merge-base.
    Branches,
    /// A pasted PR URL, parsed into source and target refs.
    PrUrl,
}

/// What a new review reads (§3 step 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub kind: SourceKind,
    /// Branches: the source branch (empty: the repo's current branch).
    /// PR URL: the source branch when the URL doesn't carry one.
    #[serde(default)]
    pub source_ref: String,
    /// Empty: the remote's default branch.
    #[serde(default)]
    pub target_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// Empty: `origin` (or the only remote).
    #[serde(default)]
    pub remote: String,
}

/// The agent a review's threads run on. Missing fields: the defaults (the
/// last ones used for a review, else the daemon's settings).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Active,
    Archived,
}

/// One stop of the digest's reading order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TourStop {
    pub path: String,
    #[serde(default)]
    pub note: String,
}

/// Which side of the diff lines are on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// The merge-base (before).
    Old,
    /// The head (after). Files outside the diff are always this side.
    New,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentKind {
    /// A question for the agent; becomes a branch of the root thread.
    Ask,
    /// The user's own note; goes only into the export.
    Note,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentState {
    Draft,
    /// An Ask whose branch is running.
    Sent,
    Answered,
    /// Its lines changed on Refresh.
    Outdated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: CommentId,
    pub review_id: ReviewId,
    pub kind: CommentKind,
    pub path: String,
    pub side: Side,
    /// 1-based, inclusive, on `side` at `anchor_sha`.
    pub line_start: u32,
    pub line_end: u32,
    pub anchor_sha: String,
    /// The selected text (or the selected lines).
    pub quote: String,
    pub body: String,
    pub state: CommentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    /// One-line answer summary (the TL;DR of the branch's latest reply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Outdated, but was answered (or sent) before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub was_sent: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A comment to create (`id: None`) or edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentDraft {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<CommentId>,
    pub kind: CommentKind,
    pub path: String,
    pub side: Side,
    pub line_start: u32,
    pub line_end: u32,
    #[serde(default)]
    pub quote: String,
    pub body: String,
    /// Send it (an Ask) right after saving: "Send now".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub send: bool,
}

/// A file marked viewed while it had this content (R12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileView {
    pub path: String,
    pub blob_sha: String,
}

/// Full state of one review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub id: ReviewId,
    pub title: String,
    pub repo_path: String,
    pub source_kind: SourceKind,
    pub source_ref: String,
    pub target_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    pub remote: String,
    pub head_sha: String,
    pub merge_base_sha: String,
    /// `None` for uncommitted reviews and archived ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    pub scratch_path: String,
    #[serde(default)]
    pub context_text: String,
    pub root_thread_id: ThreadId,
    /// The digest's reading order; `None` until it parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tour: Option<Vec<TourStop>>,
    /// The digest turn ended without a readable tour block.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_tour: bool,
    pub state: ReviewState,
    pub created_at: i64,
    pub updated_at: i64,
    /// Where the reviewed code lives on the daemon's machine: the worktree,
    /// or the repo for uncommitted reviews (archived: the repo).
    pub code_path: String,
    #[serde(default)]
    pub comments: Vec<Comment>,
    #[serde(default)]
    pub viewed: Vec<FileView>,
    /// Worktree files that differ from the PR head (R6); Refresh is
    /// blocked while not empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty: Vec<String>,
}

impl Review {
    pub fn short_head(&self) -> &str {
        &self.head_sha[..self.head_sha.len().min(8)]
    }
    pub fn drafts(&self) -> impl Iterator<Item = &Comment> {
        self.comments
            .iter()
            .filter(|c| c.kind == CommentKind::Ask && c.state == CommentState::Draft)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    Context,
    Add,
    Del,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: LineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    /// The text after the second `@@` (often the enclosing function).
    #[serde(default)]
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    /// For renames: the path at the merge-base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub additions: u32,
    pub deletions: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
    /// Too large to show; the hunks are left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub too_large: bool,
    /// The file's blob at head (empty when deleted): compared with
    /// [`FileView::blob_sha`] for viewed marks.
    #[serde(default)]
    pub blob_sha: String,
    #[serde(default)]
    pub hunks: Vec<Hunk>,
}

/// Where an export goes (R15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportTarget {
    /// Only the markdown, answered in [`ReviewServerMsg::ExportDone`] (the
    /// client copies it).
    Markdown,
    /// Saved on the daemon's machine; `None`: `<review dir>/review.md`.
    File {
        #[serde(default)]
        path: Option<String>,
    },
    /// A new chat thread in the review's repo with the export as its first
    /// message; the daemon focuses it (`UiIntent::FocusThread`).
    NewThread,
}

/// What the picker offers for a repo: its current branch and the remote's
/// default branch (§3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoInfo {
    pub repo: String,
    #[serde(default)]
    pub current_branch: String,
    #[serde(default)]
    pub default_target: String,
    #[serde(default)]
    pub remotes: Vec<String>,
    /// The repo has uncommitted changes.
    #[serde(default)]
    pub dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ReviewClientMsg {
    /// Answered with `Reviews`.
    List,
    /// Answered with `RepoInfo`.
    Inspect {
        repo: String,
    },
    /// Starts a review (fetch, worktree, root thread with the digest).
    /// Answered with `Review` and an `Ack` carrying the root thread.
    Create {
        repo: String,
        source: Source,
        #[serde(default)]
        context: String,
        #[serde(default)]
        agent: AgentChoice,
    },
    /// Subscribe this connection to one review's updates; answered with
    /// `Review` (and runs the integrity check).
    Open {
        id: ReviewId,
    },
    Close {
        id: ReviewId,
    },
    Refresh {
        id: ReviewId,
    },
    /// Answered with `DiffSummary`.
    Diff {
        id: ReviewId,
    },
    /// The whole file at the merge-base (`Old`) or head (`New`); answered
    /// with `FileText`.
    File {
        id: ReviewId,
        path: String,
        side: Side,
    },
    /// Fuzzy search over every file at head; answered with `Paths`.
    FindFile {
        id: ReviewId,
        query: String,
    },
    /// Create or edit a comment.
    Comment {
        id: ReviewId,
        draft: CommentDraft,
    },
    Delete {
        id: ReviewId,
        comment: CommentId,
    },
    /// Send these Asks (drafts; a Note in the list becomes an Ask). Empty:
    /// every draft (Submit).
    Send {
        id: ReviewId,
        #[serde(default)]
        comments: Vec<CommentId>,
    },
    MarkViewed {
        id: ReviewId,
        path: String,
        viewed: bool,
    },
    /// Reset the worktree to the PR head (integrity, R6).
    Discard {
        id: ReviewId,
    },
    Export {
        id: ReviewId,
        target: ExportTarget,
    },
    Archive {
        id: ReviewId,
    },
    Reopen {
        id: ReviewId,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ReviewServerMsg {
    /// Every review, without comments and viewed marks.
    Reviews {
        reviews: Vec<Review>,
    },
    /// A review's full state; sent to connections that have it open on any
    /// change.
    Review {
        review: Review,
    },
    DiffSummary {
        id: ReviewId,
        files: Vec<DiffFile>,
    },
    FileText {
        id: ReviewId,
        path: String,
        side: Side,
        /// `None`: the file doesn't exist on that side.
        #[serde(default)]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        binary: bool,
    },
    Paths {
        id: ReviewId,
        query: String,
        paths: Vec<String>,
    },
    RepoInfo {
        info: RepoInfo,
    },
    ExportDone {
        id: ReviewId,
        markdown: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<ThreadId>,
    },
}

impl ReviewServerMsg {
    /// The review a broadcast concerns: only connections that opened it
    /// get it.
    pub fn review_id(&self) -> Option<&str> {
        match self {
            ReviewServerMsg::Review { review } => Some(&review.id),
            _ => None,
        }
    }
}

/// The last ```` ```burrow-tour ```` block of `markdown`, parsed (§6.1).
/// `None` when there is none or it doesn't parse.
pub fn parse_tour(markdown: &str) -> Option<Vec<TourStop>> {
    let mut found = None;
    let mut lines = markdown.lines();
    while let Some(line) = lines.next() {
        let t = line.trim_start();
        let fence: String = t.chars().take_while(|&c| c == '`' || c == '~').collect();
        if fence.len() < 3 || t[fence.len()..].trim() != TOUR_FENCE {
            continue;
        }
        let mut body = String::new();
        for l in lines.by_ref() {
            if l.trim_start().starts_with(fence.as_str()) && l.trim() == fence {
                break;
            }
            body.push_str(l);
            body.push('\n');
        }
        found = Some(body);
    }
    let stops: Vec<TourStop> = serde_json::from_str(found?.trim()).ok()?;
    let stops: Vec<TourStop> = stops
        .into_iter()
        .map(|mut s| {
            s.path = s.path.trim().trim_start_matches("./").to_string();
            s
        })
        .filter(|s| !s.path.is_empty())
        .collect();
    (!stops.is_empty()).then_some(stops)
}

/// A pasted PR URL, as far as its shape tells (R2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrUrl {
    pub host: PrHost,
    pub number: u64,
    /// Source branch, when the URL carries it (Bitbucket's `?source=`).
    pub source: Option<String>,
    /// Target branch, when the URL carries it (`?dest=` / `?targetBranch=`).
    pub target: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrHost {
    GitHub,
    BitbucketCloud,
    BitbucketServer,
}

impl PrUrl {
    /// The ref on the remote that holds the PR's head commit, where the
    /// host publishes one (GitHub, Bitbucket Data Center). Bitbucket Cloud
    /// doesn't: its source branch has to be known.
    pub fn head_ref(&self) -> Option<String> {
        match self.host {
            PrHost::GitHub => Some(format!("refs/pull/{}/head", self.number)),
            PrHost::BitbucketServer => Some(format!("refs/pull-requests/{}/from", self.number)),
            PrHost::BitbucketCloud => None,
        }
    }
}

/// Parses GitHub (`/<o>/<r>/pull/<n>`), Bitbucket Cloud
/// (`bitbucket.org/<ws>/<r>/pull-requests/<n>`) and Bitbucket Data Center
/// (`/projects/<P>/repos/<r>/pull-requests/<n>`, also under `/users/`) URLs.
pub fn parse_pr_url(url: &str) -> Option<PrUrl> {
    let url = url.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, q.split('#').next().unwrap_or("")),
        None => (rest.split('#').next().unwrap_or(rest), ""),
    };
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    let host = segs.next()?.to_ascii_lowercase();
    let segs: Vec<&str> = segs.collect();
    let num_after = |key: &str| -> Option<u64> {
        let i = segs.iter().position(|s| *s == key)?;
        segs.get(i + 1)?.parse().ok()
    };
    let q = |key: &str| -> Option<String> {
        query.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == key)
                .then(|| percent_decode(v))
                .filter(|v| !v.is_empty())
        })
    };
    if let Some(n) = num_after("pull").filter(|_| !path.contains("pull-requests")) {
        return Some(PrUrl {
            host: PrHost::GitHub,
            number: n,
            source: None,
            target: None,
        });
    }
    let n = num_after("pull-requests")?;
    let kind = if host == "bitbucket.org" || host.ends_with(".bitbucket.org") {
        PrHost::BitbucketCloud
    } else {
        PrHost::BitbucketServer
    };
    Some(PrUrl {
        host: kind,
        number: n,
        source: q("source").or_else(|| q("sourceBranch")).map(strip_heads),
        target: q("dest")
            .or_else(|| q("targetBranch"))
            .or_else(|| q("destination"))
            .map(strip_heads),
    })
}

fn strip_heads(s: String) -> String {
    s.strip_prefix("refs/heads/")
        .map(str::to_string)
        .unwrap_or(s)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                Ok(v) => {
                    out.push(v);
                    i += 3;
                    continue;
                }
                Err(_) => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientEnvelope, ClientMsg, ServerEvent, ServerMsg};

    #[test]
    fn review_messages_nest_under_type_review() {
        let env = ClientEnvelope {
            req: Some(3),
            msg: ClientMsg::Review(ReviewClientMsg::File {
                id: "r1".into(),
                path: "src/a.rs".into(),
                side: Side::Old,
            }),
        };
        let s = serde_json::to_string(&env).unwrap();
        assert_eq!(
            s,
            r#"{"req":3,"type":"review","op":"file","id":"r1","path":"src/a.rs","side":"old"}"#
        );
        assert_eq!(serde_json::from_str::<ClientEnvelope>(&s).unwrap(), env);
        let m = ServerMsg {
            seq: 1,
            event: ServerEvent::Review(ReviewServerMsg::Paths {
                id: "r1".into(),
                query: "a".into(),
                paths: vec!["a".into()],
            }),
        };
        let s = serde_json::to_string(&m).unwrap();
        assert!(s.contains(r#""type":"review","op":"paths""#), "{s}");
        assert_eq!(serde_json::from_str::<ServerMsg>(&s).unwrap(), m);
        let s = r#"{"type":"review","op":"list"}"#;
        assert_eq!(
            serde_json::from_str::<ClientEnvelope>(s).unwrap().msg,
            ClientMsg::Review(ReviewClientMsg::List)
        );
    }

    #[test]
    fn tour_takes_the_last_block() {
        let md = "Intro\n\n```burrow-tour\n[{\"path\":\"old.rs\",\"note\":\"x\"}]\n```\n\nRedo:\n\n```burrow-tour\n[\n  {\"path\": \"./src/foo.rs\", \"note\": \"Start here.\"},\n  {\"path\": \"src/bar.rs\"}\n]\n```\n";
        let t = parse_tour(md).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].path, "src/foo.rs");
        assert_eq!(t[1].note, "");
        assert_eq!(parse_tour("```burrow-tour\nnot json\n```"), None);
        assert_eq!(parse_tour("```json\n[]\n```"), None);
    }

    #[test]
    fn pr_urls() {
        let g = parse_pr_url("https://github.com/o/r/pull/42/files").unwrap();
        assert_eq!(g.host, PrHost::GitHub);
        assert_eq!(g.number, 42);
        assert_eq!(g.head_ref().unwrap(), "refs/pull/42/head");
        let c = parse_pr_url(
            "https://bitbucket.org/ws/repo/pull-requests/7?source=feature%2Fx&dest=main",
        )
        .unwrap();
        assert_eq!(c.host, PrHost::BitbucketCloud);
        assert_eq!(c.source.as_deref(), Some("feature/x"));
        assert_eq!(c.target.as_deref(), Some("main"));
        assert_eq!(c.head_ref(), None);
        let s =
            parse_pr_url("https://git.corp.example/projects/P/repos/r/pull-requests/12/overview")
                .unwrap();
        assert_eq!(s.host, PrHost::BitbucketServer);
        assert_eq!(s.head_ref().unwrap(), "refs/pull-requests/12/from");
        assert_eq!(parse_pr_url("https://example.com/nothing"), None);
    }
}
