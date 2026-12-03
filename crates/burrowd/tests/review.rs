//! Burrow Review's daemon side (docs/REVIEW-SPEC.md, R-M1/R-M3/R-M5) on
//! fixture repositories, with fake-claude as the agent.

#![cfg(feature = "review")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use burrow_protocol::review::Review;
use burrow_protocol::review::{
    CommentDraft, CommentKind, CommentState, ExportTarget, ReviewClientMsg, ReviewServerMsg,
    ReviewState, Side, Source, SourceKind,
};
use burrow_protocol::{ClientEnvelope, ClientMsg, ErrorCode, ServerEvent, ThreadState};
use burrowd::{Daemon, DaemonConfig};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn lines(n: usize, f: impl Fn(usize) -> String) -> String {
    (1..=n).map(|i| f(i) + "\n").collect()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    upstream: PathBuf,
    work: PathBuf,
    daemon: Daemon,
    argv_log: PathBuf,
}

async fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let upstream = root.join("upstream");
    std::fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q", "-b", "main"]);
    std::fs::write(upstream.join("a.txt"), lines(30, |i| format!("line {i}"))).unwrap();
    std::fs::write(upstream.join("keep.txt"), "keep\n").unwrap();
    git(&upstream, &["add", "."]);
    git(&upstream, &["commit", "-qm", "base"]);
    git(&upstream, &["checkout", "-qb", "feature"]);
    std::fs::write(
        upstream.join("a.txt"),
        lines(30, |i| match i {
            10 => "line ten, changed".into(),
            _ => format!("line {i}"),
        }),
    )
    .unwrap();
    std::fs::write(upstream.join("new.txt"), "brand new\n").unwrap();
    git(&upstream, &["add", "."]);
    git(&upstream, &["commit", "-qm", "feature work"]);
    git(&upstream, &["checkout", "-q", "main"]);
    let work = root.join("work");
    let up = upstream.to_string_lossy().into_owned();
    let w = work.to_string_lossy().into_owned();
    git(&root, &["clone", "-q", &up, &w]);

    let data = root.join("data");
    let claude = root.join("claude");
    std::fs::create_dir_all(claude.join("projects")).unwrap();
    let argv_log = root.join("argv.jsonl");
    let mut cfg = DaemonConfig::new(data);
    cfg.claude.bin = burrow_adapter::testing::fake_claude_bin();
    cfg.claude.config_dir = Some(claude);
    cfg.claude.extra_env = vec![
        ("FAKE_CLAUDE_DELAY_MS".into(), "1".into()),
        (
            "FAKE_CLAUDE_LOG".into(),
            argv_log.to_string_lossy().into_owned(),
        ),
    ];
    cfg.mirror_sessions = false;
    cfg.watch_sessions = false;
    let daemon = Daemon::start(cfg).await.unwrap();
    Fixture {
        _tmp: tmp,
        upstream,
        work,
        daemon,
        argv_log,
    }
}

impl Fixture {
    async fn call(&self, m: ReviewClientMsg) -> Result<Vec<ServerEvent>, (ErrorCode, String)> {
        let mut subs = self.daemon.subscriptions();
        let evs = self
            .daemon
            .handle(
                ClientEnvelope {
                    req: Some(1),
                    msg: ClientMsg::Review(m),
                },
                &mut subs,
            )
            .await;
        for e in &evs {
            if let ServerEvent::Error { code, message, .. } = e {
                return Err((*code, message.clone()));
            }
        }
        Ok(evs)
    }

    async fn ok(&self, m: ReviewClientMsg) -> Vec<ServerEvent> {
        let what = format!("{m:?}");
        self.call(m)
            .await
            .unwrap_or_else(|e| panic!("{what}: {e:?}"))
    }

    async fn review(&self, id: &str) -> Review {
        for e in self.ok(ReviewClientMsg::Open { id: id.into() }).await {
            if let ServerEvent::Review(ReviewServerMsg::Review { review }) = e {
                return review;
            }
        }
        panic!("no review")
    }

    /// Polls until `pred` holds for the review.
    async fn wait(&self, id: &str, what: &str, pred: impl Fn(&Review) -> bool) -> Review {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let r = self.review(id).await;
            if pred(&r) {
                return r;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}: {r:#?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn idle(&self, thread: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while self
            .daemon
            .thread(thread)
            .is_none_or(|t| t.state != ThreadState::Idle)
        {
            assert!(tokio::time::Instant::now() < deadline, "thread never idle");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn create(&self, source: Source, context: &str) -> Review {
        let evs = self
            .ok(ReviewClientMsg::Create {
                repo: self.work.to_string_lossy().into_owned(),
                source,
                context: context.into(),
                agent: Default::default(),
            })
            .await;
        evs.into_iter()
            .find_map(|e| match e {
                ServerEvent::Review(ReviewServerMsg::Review { review }) => Some(review),
                _ => None,
            })
            .expect("Create answers with the review")
    }

    async fn draft(&self, id: &str, kind: CommentKind, line: u32, body: &str) -> String {
        let before: Vec<String> = self
            .review(id)
            .await
            .comments
            .into_iter()
            .map(|c| c.id)
            .collect();
        self.ok(ReviewClientMsg::Comment {
            id: id.into(),
            draft: CommentDraft {
                id: None,
                kind,
                path: "a.txt".into(),
                side: Side::New,
                line_start: line,
                line_end: line,
                quote: String::new(),
                body: body.into(),
                send: false,
            },
        })
        .await;
        self.review(id)
            .await
            .comments
            .into_iter()
            .find(|c| !before.contains(&c.id))
            .unwrap()
            .id
    }
}

const DIGEST: &str = "Review of the feature\n\n[[reply:## 1. Purpose\\nChanges line ten.\\n\\n## 2. Approach\\nEdit in place.\\n\\n## 3. Stands out\\nNothing.\\n\\n```burrow-tour\\n[{\"path\": \"new.txt\", \"note\": \"Start here.\"}, {\"path\": \"a.txt\", \"note\": \"Then this.\"}]\\n```]]";

#[tokio::test]
async fn a_branch_review_from_create_to_archive() {
    let f = fixture().await;
    let r = f
        .create(
            Source {
                kind: SourceKind::Branches,
                source_ref: "feature".into(),
                target_ref: "main".into(),
                pr_url: None,
                remote: String::new(),
            },
            DIGEST,
        )
        .await;
    assert_eq!(r.title, "Review of the feature");
    assert_eq!(r.remote, "origin");
    let wt = PathBuf::from(r.worktree_path.clone().expect("a worktree"));
    assert_eq!(r.code_path, wt.to_string_lossy());
    // R5: the PR shows as uncommitted changes in the worktree.
    let status = git(&wt, &["status", "--porcelain"]);
    assert!(status.contains("M a.txt"), "{status}");
    assert!(status.contains(" A new.txt"), "{status}");
    assert_eq!(
        std::fs::read_to_string(wt.join("new.txt")).unwrap(),
        "brand new\n"
    );
    // The user's checkout is untouched.
    assert_eq!(git(&f.work, &["status", "--porcelain"]), "");
    assert_eq!(git(&f.work, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");

    // The diff the window shows.
    let evs = f.ok(ReviewClientMsg::Diff { id: r.id.clone() }).await;
    let files = evs
        .iter()
        .find_map(|e| match e {
            ServerEvent::Review(ReviewServerMsg::DiffSummary { files, .. }) => Some(files.clone()),
            _ => None,
        })
        .unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["a.txt", "new.txt"]);
    assert_eq!((files[0].additions, files[0].deletions), (1, 1));

    // Files at either side, and any file of the repo.
    let text = |evs: Vec<ServerEvent>| {
        evs.into_iter()
            .find_map(|e| match e {
                ServerEvent::Review(ReviewServerMsg::FileText { text, .. }) => Some(text),
                _ => None,
            })
            .unwrap()
    };
    let old = text(
        f.ok(ReviewClientMsg::File {
            id: r.id.clone(),
            path: "a.txt".into(),
            side: Side::Old,
        })
        .await,
    )
    .unwrap();
    assert!(old.contains("line 10\n"));
    let none = text(
        f.ok(ReviewClientMsg::File {
            id: r.id.clone(),
            path: "new.txt".into(),
            side: Side::Old,
        })
        .await,
    );
    assert_eq!(none, None);
    assert!(
        f.call(ReviewClientMsg::File {
            id: r.id.clone(),
            path: "../secret".into(),
            side: Side::New,
        })
        .await
        .is_err()
    );
    let evs = f
        .ok(ReviewClientMsg::FindFile {
            id: r.id.clone(),
            query: "kp".into(),
        })
        .await;
    assert!(evs.iter().any(|e| matches!(e,
        ServerEvent::Review(ReviewServerMsg::Paths { paths, .. }) if paths.first().map(String::as_str) == Some("keep.txt"))));

    // The digest's tour.
    let root = r.root_thread_id.clone();
    assert!(
        f.daemon
            .thread(&root)
            .unwrap()
            .title
            .unwrap()
            .starts_with("Review: ")
    );
    let r = f.wait(&r.id, "the tour", |r| r.tour.is_some()).await;
    let tour = r.tour.clone().unwrap();
    assert_eq!(tour[0].path, "new.txt");
    assert_eq!(tour[1].note, "Then this.");
    assert!(!r.no_tour);
    // The sandbox reached the agent (R6).
    let argv = std::fs::read_to_string(&f.argv_log).unwrap();
    let rule = format!("Edit(/{}/**)", wt.display());
    assert!(argv.contains(&rule), "{rule} not in {argv}");
    assert!(argv.contains(&*r.scratch_path), "scratch is an --add-dir");

    // Asks and Notes (R8, R9), answered as branches (R7, §6.3).
    let ask = f
        .draft(
            &r.id,
            CommentKind::Ask,
            10,
            "Why this? [[reply:TL;DR: it changes ten.\\nMore detail.]]",
        )
        .await;
    let note = f.draft(&r.id, CommentKind::Note, 12, "Rename this.").await;
    let viewed_ask = f
        .draft(
            &r.id,
            CommentKind::Ask,
            20,
            "And here? [[reply:**TL;DR:** fine as is.]]",
        )
        .await;
    let rr = f.review(&r.id).await;
    assert_eq!(rr.drafts().count(), 2);
    let c = rr.comments.iter().find(|c| c.id == ask).unwrap();
    assert_eq!(c.quote, "line ten, changed");
    f.ok(ReviewClientMsg::Send {
        id: r.id.clone(),
        comments: vec![],
    })
    .await;
    let rr = f
        .wait(&r.id, "answers", |r| {
            r.comments
                .iter()
                .filter(|c| c.kind == CommentKind::Ask)
                .all(|c| c.state == CommentState::Answered)
        })
        .await;
    let c = rr.comments.iter().find(|c| c.id == ask).unwrap();
    assert_eq!(c.summary.as_deref(), Some("it changes ten."));
    let thread = f.daemon.thread(c.thread_id.as_ref().unwrap()).unwrap();
    assert_eq!(thread.parent_id.as_deref(), Some(root.as_str()));
    assert!(thread.anchor.as_ref().unwrap().checkpoint);
    let first = f.daemon.transcript(&thread.id).await.unwrap();
    let prompt = &first
        .iter()
        .find(|m| m.role == burrow_protocol::Role::User)
        .unwrap()
        .markdown;
    assert!(prompt.contains("`a.txt:10`"), "{prompt}");
    assert!(prompt.contains("+line ten, changed"), "the hunk: {prompt}");
    assert!(prompt.contains("one-line TL;DR"), "{prompt}");
    assert_eq!(
        rr.comments
            .iter()
            .find(|c| c.id == viewed_ask)
            .unwrap()
            .summary
            .as_deref(),
        Some("fine as is.")
    );
    let n = rr.comments.iter().find(|c| c.id == note).unwrap();
    assert_eq!((n.kind, n.state), (CommentKind::Note, CommentState::Draft));

    // Viewed marks (R12).
    for p in ["a.txt", "new.txt"] {
        f.ok(ReviewClientMsg::MarkViewed {
            id: r.id.clone(),
            path: p.into(),
            viewed: true,
        })
        .await;
    }
    assert_eq!(f.review(&r.id).await.viewed.len(), 2);

    // Integrity (R6): a stray write is flagged and blocks Refresh; Discard
    // puts the PR back.
    std::fs::write(wt.join("stray.txt"), "oops\n").unwrap();
    std::fs::write(wt.join("keep.txt"), "edited\n").unwrap();
    let dirty = f.wait(&r.id, "dirty", |r| !r.dirty.is_empty()).await;
    assert_eq!(dirty.dirty, ["keep.txt", "stray.txt"]);
    let err = f
        .call(ReviewClientMsg::Refresh { id: r.id.clone() })
        .await
        .unwrap_err();
    assert_eq!(err.0, ErrorCode::Busy);
    f.ok(ReviewClientMsg::Discard { id: r.id.clone() }).await;
    assert!(f.review(&r.id).await.dirty.is_empty());
    assert!(!wt.join("stray.txt").exists());
    assert_eq!(
        std::fs::read_to_string(wt.join("keep.txt")).unwrap(),
        "keep\n"
    );
    assert!(git(&wt, &["status", "--porcelain"]).contains(" A new.txt"));

    // The PR moves: a line inserted on top (the Ask's line moves down) and
    // line 12 changed (the Note is outdated).
    git(&f.upstream, &["checkout", "-q", "feature"]);
    let mut moved = String::from("inserted\n");
    moved.push_str(&lines(30, |i| match i {
        10 => "line ten, changed".into(),
        12 => "line twelve, changed".into(),
        _ => format!("line {i}"),
    }));
    std::fs::write(f.upstream.join("a.txt"), moved).unwrap();
    git(&f.upstream, &["commit", "-qam", "more"]);
    let new_head = git(&f.upstream, &["rev-parse", "HEAD"]);
    git(&f.upstream, &["checkout", "-q", "main"]);
    f.ok(ReviewClientMsg::Refresh { id: r.id.clone() }).await;
    let rr = f.review(&r.id).await;
    assert_eq!(rr.head_sha, new_head);
    assert!(
        std::fs::read_to_string(wt.join("a.txt"))
            .unwrap()
            .starts_with("inserted\n")
    );
    let c = rr.comments.iter().find(|c| c.id == ask).unwrap();
    assert_eq!((c.line_start, c.state), (11, CommentState::Answered));
    let n = rr.comments.iter().find(|c| c.id == note).unwrap();
    assert_eq!(n.state, CommentState::Outdated);
    let viewed: Vec<&str> = rr.viewed.iter().map(|v| v.path.as_str()).collect();
    assert_eq!(
        viewed,
        ["new.txt"],
        "a.txt changed, so it's no longer viewed"
    );
    assert!(rr.dirty.is_empty());

    // Export (R15).
    let evs = f
        .ok(ReviewClientMsg::Export {
            id: r.id.clone(),
            target: ExportTarget::File { path: None },
        })
        .await;
    let (md, path) = evs
        .iter()
        .find_map(|e| match e {
            ServerEvent::Review(ReviewServerMsg::ExportDone { markdown, path, .. }) => {
                Some((markdown.clone(), path.clone().unwrap()))
            }
            _ => None,
        })
        .unwrap();
    assert!(
        md.starts_with("# Review: Review of the feature (feature → main, "),
        "{md}"
    );
    assert!(
        md.contains("## Summary\n\n## 1. Purpose\nChanges line ten."),
        "{md}"
    );
    assert!(!md.contains("Stands out"), "{md}");
    assert!(
        md.contains("## Notes\n\n- `a.txt:12` — Rename this."),
        "{md}"
    );
    assert!(md.contains("→ it changes ten."), "{md}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), md);

    // Archive drops the worktree, Reopen brings it back (R16).
    f.ok(ReviewClientMsg::Archive { id: r.id.clone() }).await;
    let rr = f.review(&r.id).await;
    assert_eq!(rr.state, ReviewState::Archived);
    assert!(rr.worktree_path.is_none() && !wt.exists());
    f.ok(ReviewClientMsg::Reopen { id: r.id.clone() }).await;
    let rr = f.review(&r.id).await;
    assert_eq!(rr.state, ReviewState::Active);
    assert!(wt.join("new.txt").exists());
    assert_eq!(rr.comments.len(), 3);
    f.idle(&root).await;
}

#[tokio::test]
async fn uncommitted_changes_and_bad_sources() {
    let f = fixture().await;
    std::fs::write(f.work.join("keep.txt"), "keep, edited\n").unwrap();
    std::fs::write(f.work.join("fresh.txt"), "untracked\n").unwrap();
    let r = f
        .create(
            Source {
                kind: SourceKind::Uncommitted,
                source_ref: String::new(),
                target_ref: String::new(),
                pr_url: None,
                remote: String::new(),
            },
            "[[reply:No tour here.]]",
        )
        .await;
    assert!(r.worktree_path.is_none());
    assert_eq!(r.code_path, f.work.to_string_lossy());
    let evs = f.ok(ReviewClientMsg::Diff { id: r.id.clone() }).await;
    let files = evs
        .iter()
        .find_map(|e| match e {
            ServerEvent::Review(ReviewServerMsg::DiffSummary { files, .. }) => Some(files.clone()),
            _ => None,
        })
        .unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["fresh.txt", "keep.txt"]);
    assert!(!files[0].blob_sha.is_empty());
    let r = f.wait(&r.id, "no tour", |r| r.no_tour).await;
    assert!(r.tour.is_none());
    // The user's index is untouched (no intent-to-add here).
    assert!(git(&f.work, &["status", "--porcelain"]).contains("?? fresh.txt"));
    f.idle(&r.root_thread_id).await;

    let err = f
        .call(ReviewClientMsg::Create {
            repo: f.work.to_string_lossy().into_owned(),
            source: Source {
                kind: SourceKind::PrUrl,
                source_ref: String::new(),
                target_ref: String::new(),
                pr_url: Some("https://bitbucket.org/ws/repo/pull-requests/3".into()),
                remote: String::new(),
            },
            context: String::new(),
            agent: Default::default(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.0, ErrorCode::BadRequest);
    assert!(err.1.contains("source branch"), "{}", err.1);
    let err = f
        .call(ReviewClientMsg::Create {
            repo: f.work.to_string_lossy().into_owned(),
            source: Source {
                kind: SourceKind::Branches,
                source_ref: "no-such-branch".into(),
                target_ref: "main".into(),
                pr_url: None,
                remote: String::new(),
            },
            context: String::new(),
            agent: Default::default(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.0, ErrorCode::BadRequest, "{}", err.1);
    // Failed creates leave nothing behind.
    let evs = f.ok(ReviewClientMsg::List).await;
    let n = evs
        .iter()
        .find_map(|e| match e {
            ServerEvent::Review(ReviewServerMsg::Reviews { reviews }) => Some(reviews.len()),
            _ => None,
        })
        .unwrap();
    assert_eq!(n, 1);
    let info = f
        .ok(ReviewClientMsg::Inspect {
            repo: f
                .work
                .join("..")
                .join("work")
                .to_string_lossy()
                .into_owned(),
        })
        .await;
    assert!(info.iter().any(|e| matches!(e,
        ServerEvent::Review(ReviewServerMsg::RepoInfo { info })
            if info.current_branch == "main" && info.default_target == "main" && info.dirty)));
}

/// UI intents go to the most recently focused window of the kind that
/// handles them; a Reveal prefers a review window on that repo (§7).
#[tokio::test]
async fn intents_reach_the_right_window() {
    use burrow_protocol::{UiIntent, WindowKind};
    let f = fixture().await;
    let r = f
        .create(
            Source {
                kind: SourceKind::Branches,
                source_ref: "feature".into(),
                target_ref: "main".into(),
                pr_url: None,
                remote: String::new(),
            },
            "[[reply:Short.]]",
        )
        .await;
    let d = &f.daemon;
    let window = |kind: WindowKind, review: Option<String>| {
        let mut subs = d.subscriptions();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        subs.set_direct(tx);
        (subs, rx, kind, review)
    };
    async fn send_from(d: &Daemon, subs: &mut burrowd::core::Subscriptions, msg: ClientMsg) {
        d.handle(ClientEnvelope { req: None, msg }, subs).await;
    }
    let mut chat1 = window(WindowKind::Chat, None);
    let mut chat2 = window(WindowKind::Chat, None);
    let mut other_review = window(WindowKind::Review, Some("nope".into()));
    let mut this_review = window(WindowKind::Review, Some(r.id.clone()));
    for w in [&mut chat1, &mut chat2, &mut this_review, &mut other_review] {
        let msg = ClientMsg::WindowFocused {
            kind: w.2,
            review: w.3.clone(),
            focused: true,
        };
        send_from(d, &mut w.0, msg).await;
    }
    // chat1 is focused again, last.
    send_from(
        d,
        &mut chat1.0,
        ClientMsg::WindowFocused {
            kind: WindowKind::Chat,
            review: None,
            focused: true,
        },
    )
    .await;
    let focus = UiIntent::FocusThread {
        thread: "t1".into(),
    };
    send_from(
        d,
        &mut chat2.0,
        ClientMsg::Intent {
            intent: focus.clone(),
        },
    )
    .await;
    assert_eq!(
        chat1.1.try_recv().ok(),
        Some(ServerEvent::Intent { intent: focus })
    );
    assert!(chat2.1.try_recv().is_err());
    let wt = r.worktree_path.clone().unwrap();
    let reveal = UiIntent::Reveal {
        repo: wt,
        path: "a.txt".into(),
        line: Some(10),
    };
    send_from(
        d,
        &mut chat1.0,
        ClientMsg::Intent {
            intent: reveal.clone(),
        },
    )
    .await;
    assert_eq!(
        this_review.1.try_recv().ok(),
        Some(ServerEvent::Intent { intent: reveal }),
        "the window on that review, though the other was focused later"
    );
    assert!(other_review.1.try_recv().is_err());
    // A closed window no longer counts.
    drop(chat1);
    let focus = UiIntent::FocusThread {
        thread: "t2".into(),
    };
    send_from(
        d,
        &mut this_review.0,
        ClientMsg::Intent {
            intent: focus.clone(),
        },
    )
    .await;
    assert_eq!(
        chat2.1.try_recv().ok(),
        Some(ServerEvent::Intent { intent: focus })
    );
    f.idle(&r.root_thread_id).await;
}
