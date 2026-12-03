//! A canned review for the `demo-review` scenes (screenshots, headless
//! tests): no daemon.

use std::rc::Rc;

use burrow_protocol::review::{
    Comment, CommentKind, CommentState, DiffFile, DiffLine, FileStatus, FileView, Hunk, LineKind,
    Review, ReviewState, Side, SourceKind, TourStop,
};

use super::{Mode, Text};
use crate::State;

const OLD: &str = "use std::time::Duration;\n\npub struct Cache {\n    ttl: Duration,\n}\n\nimpl Cache {\n    pub fn new() -> Self {\n        Cache { ttl: Duration::from_secs(60) }\n    }\n\n    pub fn get(&self, key: &str) -> Option<String> {\n        None\n    }\n}\n";
const NEW: &str = "use std::collections::HashMap;\nuse std::time::{Duration, Instant};\n\npub struct Cache {\n    ttl: Duration,\n    items: HashMap<String, (Instant, String)>,\n}\n\nimpl Cache {\n    pub fn new(ttl: Duration) -> Self {\n        Cache { ttl, items: HashMap::new() }\n    }\n\n    pub fn get(&self, key: &str) -> Option<String> {\n        let (at, v) = self.items.get(key)?;\n        (at.elapsed() < self.ttl).then(|| v.clone())\n    }\n}\n";

fn line(kind: LineKind, old: Option<u32>, new: Option<u32>, text: &str) -> DiffLine {
    DiffLine {
        kind,
        old,
        new,
        text: text.into(),
    }
}

fn comment(id: &str, kind: CommentKind, state: CommentState, line: u32, body: &str) -> Comment {
    Comment {
        id: id.into(),
        review_id: "demo".into(),
        kind,
        path: "src/cache.rs".into(),
        side: Side::New,
        line_start: line,
        line_end: line,
        anchor_sha: "b7e1".into(),
        quote: String::new(),
        body: body.into(),
        state,
        thread_id: (state != CommentState::Draft && kind == CommentKind::Ask)
            .then(|| format!("t-{id}")),
        summary: (state == CommentState::Answered).then(|| {
            "Entries expire lazily on read; nothing evicts them, so the map only grows.".into()
        }),
        was_sent: state != CommentState::Draft,
        created_at: 0,
        updated_at: 0,
    }
}

pub fn load(s: &mut State) {
    use LineKind::*;
    let hunk = Hunk {
        old_start: 1,
        old_lines: 14,
        new_start: 1,
        new_lines: 17,
        header: String::new(),
        lines: vec![
            line(Del, Some(1), None, "use std::time::Duration;"),
            line(Add, None, Some(1), "use std::collections::HashMap;"),
            line(Add, None, Some(2), "use std::time::{Duration, Instant};"),
            line(Context, Some(2), Some(3), ""),
            line(Context, Some(3), Some(4), "pub struct Cache {"),
            line(Context, Some(4), Some(5), "    ttl: Duration,"),
            line(
                Add,
                None,
                Some(6),
                "    items: HashMap<String, (Instant, String)>,",
            ),
            line(Context, Some(5), Some(7), "}"),
        ],
    };
    let files = vec![
        DiffFile {
            path: "src/cache.rs".into(),
            old_path: None,
            status: FileStatus::Modified,
            additions: 7,
            deletions: 4,
            binary: false,
            too_large: false,
            blob_sha: "b7e1".into(),
            hunks: vec![hunk],
        },
        DiffFile {
            path: "src/server/handlers.rs".into(),
            old_path: None,
            status: FileStatus::Modified,
            additions: 12,
            deletions: 3,
            binary: false,
            too_large: false,
            blob_sha: "c001".into(),
            hunks: Vec::new(),
        },
        DiffFile {
            path: "docs/cache.md".into(),
            old_path: None,
            status: FileStatus::Added,
            additions: 20,
            deletions: 0,
            binary: false,
            too_large: false,
            blob_sha: "d00c".into(),
            hunks: Vec::new(),
        },
    ];
    let r = Review {
        id: "demo".into(),
        title: "Cache with TTL".into(),
        repo_path: "/home/me/shop".into(),
        source_kind: SourceKind::Branches,
        source_ref: "feature/cache".into(),
        target_ref: "main".into(),
        pr_url: Some("https://github.com/acme/shop/pull/42".into()),
        remote: "origin".into(),
        head_sha: "b7e1c0ffee".into(),
        merge_base_sha: "a1b2c3d4".into(),
        worktree_path: Some("/home/me/.local/share/burrow/reviews/demo/code".into()),
        scratch_path: "/home/me/.local/share/burrow/reviews/demo/scratch".into(),
        context_text: String::new(),
        root_thread_id: "t-root".into(),
        tour: Some(vec![
            TourStop {
                path: "src/cache.rs".into(),
                note: "Start here: the cache now stores entries with their insert time.".into(),
            },
            TourStop {
                path: "src/server/handlers.rs".into(),
                note: "Uses the cache on the product endpoint.".into(),
            },
        ]),
        no_tour: false,
        state: ReviewState::Active,
        created_at: 0,
        updated_at: 0,
        code_path: "/home/me/.local/share/burrow/reviews/demo/code".into(),
        comments: vec![
            comment(
                "c1",
                CommentKind::Ask,
                CommentState::Answered,
                6,
                "Is anything evicting old entries from this map?",
            ),
            comment(
                "c2",
                CommentKind::Note,
                CommentState::Draft,
                2,
                "Instant is fine here, not SystemTime.",
            ),
            comment(
                "c3",
                CommentKind::Ask,
                CommentState::Draft,
                7,
                "Why a tuple and not a struct?",
            ),
        ],
        viewed: vec![FileView {
            path: "docs/cache.md".into(),
            blob_sha: "d00c".into(),
        }],
        dirty: Vec::new(),
    };
    let ui = &mut s.review;
    ui.on = true;
    ui.reviews = Some(vec![r.clone()]);
    ui.current = Some(r);
    ui.files = Some(files);
    ui.mode = Mode::Diff;
    ui.texts.insert(
        ("src/cache.rs".into(), Side::Old),
        Text::Ready(Rc::from(OLD)),
    );
    ui.texts.insert(
        ("src/cache.rs".into(), Side::New),
        Text::Ready(Rc::from(NEW)),
    );
    ui.file = Some("src/cache.rs".into());
    ui.rebuild();
}

/// The picker, with a review listed.
pub fn load_picker(s: &mut State) {
    load(s);
    let ui = &mut s.review;
    ui.current = None;
    ui.files = None;
    ui.file = None;
    ui.picker.repo = rune::TextEdit::new("/home/me/shop");
    ui.picker.source = rune::TextEdit::new("feature/search");
    ui.picker.target = rune::TextEdit::new("main");
    ui.rebuild();
}
