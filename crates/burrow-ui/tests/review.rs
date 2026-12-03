//! Headless tests of the review window (docs/REVIEW-SPEC.md §8): the demo
//! review renders, keys move and switch views, comments go out as the
//! daemon expects, and a Reveal from the chat window lands on its line.
#![cfg(feature = "review")]

use burrow_protocol::{ServerMsg, UiIntent};
use burrow_ui::{State, view};
use rune::{Env, Key, KeyEvent, Mods, Runtime};
use rune_kit::diff::{LineRange, LineRef, Side};

fn runtime() -> Runtime<State> {
    let mut s = State::default();
    burrow_ui::review::demo::load(&mut s);
    let mut rt = Runtime::new(
        s,
        view,
        (1280.0, 800.0),
        Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.on_key = Some(burrow_ui::on_key);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt
}

fn key(rt: &mut Runtime<State>, t: &str) {
    rt.key(KeyEvent {
        key: Key::Text(t.into()),
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
}

/// Review requests sent so far, as JSON.
fn sent(rt: &Runtime<State>) -> Vec<serde_json::Value> {
    rt.state
        .outbox
        .iter()
        .map(|f| serde_json::from_str(f).unwrap())
        .filter(|v: &serde_json::Value| v["type"] == "review")
        .collect()
}

fn apply(rt: &mut Runtime<State>, ev: serde_json::Value) {
    let mut v = ev;
    v["seq"] = 1.into();
    let msg: ServerMsg = serde_json::from_value(v).unwrap();
    rt.update(move |s, tx| {
        s.apply(&msg, tx);
    });
    rt.frame(1.0 / 60.0);
}

#[test]
fn the_demo_review_shows_its_files_and_cards() {
    let rt = runtime();
    for id in ["c1", "c2", "c3"] {
        assert!(rt.find(&format!("card-{id}")).is_some(), "card {id}");
    }
    for f in ["src/cache.rs", "src/server/handlers.rs", "docs/cache.md"] {
        assert!(rt.find(&format!("file-{f}")).is_some(), "file {f}");
    }
}

#[test]
fn keys_move_through_files_and_views() {
    let mut rt = runtime();
    key(&mut rt, "n");
    assert_eq!(
        rt.state.review.file.as_deref(),
        Some("src/server/handlers.rs")
    );
    // Both sides of the new file are asked for.
    let files: Vec<_> = sent(&rt)
        .into_iter()
        .filter(|v| v["op"] == "file")
        .collect();
    assert_eq!(files.len(), 2, "{files:?}");
    key(&mut rt, "p");
    assert_eq!(rt.state.review.file.as_deref(), Some("src/cache.rs"));
    key(&mut rt, "2");
    assert_eq!(rt.state.review.mode, burrow_ui::review::Mode::After);
    key(&mut rt, "3");
    assert_eq!(rt.state.review.mode, burrow_ui::review::Mode::Diff);
    // `v` marks the file viewed.
    key(&mut rt, "v");
    let v = sent(&rt)
        .into_iter()
        .rfind(|v| v["op"] == "mark_viewed")
        .unwrap();
    assert_eq!(v["path"], "src/cache.rs");
    assert_eq!(v["viewed"], true);
    // `]` goes to the first comment in file and line order.
    key(&mut rt, "]");
    assert_eq!(rt.state.review.file.as_deref(), Some("src/cache.rs"));
}

#[test]
fn a_comment_is_saved_or_sent_now() {
    let mut rt = runtime();
    rt.update(|s, tx| {
        let at = LineRef::new(Side::New, 9);
        s.start_comment(
            LineRange {
                file: 0,
                start: at,
                end: LineRef::new(Side::New, 11),
            },
            tx,
        );
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("compose-card").is_some(), "the comment box shows");
    rt.update(|s, _| {
        s.review.compose.as_mut().unwrap().edit = rune::TextEdit::new("Why take the ttl here?")
    });
    rt.update(|s, _| s.save_comment(true));
    rt.frame(1.0 / 60.0);
    let c = sent(&rt)
        .into_iter()
        .rfind(|v| v["op"] == "comment")
        .unwrap();
    let d = &c["draft"];
    assert_eq!(d["kind"], "ask");
    assert_eq!(d["side"], "new");
    assert_eq!(
        (d["line_start"].as_u64(), d["line_end"].as_u64()),
        (Some(9), Some(11))
    );
    assert_eq!(d["send"], true);
    assert!(rt.state.review.compose.is_none());
    // Ctrl+Enter sends the drafts.
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            cmd: true,
            ctrl: true,
            ..Default::default()
        },
    });
    rt.frame(1.0 / 60.0);
    let s = sent(&rt).into_iter().rfind(|v| v["op"] == "send").unwrap();
    assert_eq!(s["comments"], serde_json::json!([]));
}

#[test]
fn a_reveal_opens_the_file_at_its_line() {
    let mut rt = runtime();
    let intent = UiIntent::Reveal {
        repo: "/home/me/shop".into(),
        path: "/home/me/.local/share/burrow/reviews/demo/code/src/server/handlers.rs".into(),
        line: Some(40),
    };
    apply(
        &mut rt,
        serde_json::json!({"type": "intent", "intent": serde_json::to_value(&intent).unwrap()}),
    );
    assert_eq!(
        rt.state.review.file.as_deref(),
        Some("src/server/handlers.rs")
    );
    // Line 40 is in no hunk: the whole file at head.
    assert_eq!(rt.state.review.mode, burrow_ui::review::Mode::After);
    // A new diff for the review keeps the file on screen.
    apply(
        &mut rt,
        serde_json::json!({"type": "review", "op": "file_text", "id": "demo",
            "path": "src/server/handlers.rs", "side": "new", "text": "fn a() {}\n"}),
    );
    assert!(!rt.state.review.diff.files().is_empty());
}

#[test]
fn chat_replies_link_file_references() {
    let l = burrow_ui::links::linkify("Look at `src/cache.rs:6`.").unwrap();
    assert!(l.text.contains("](burrow-reveal:src/cache.rs:6)"));
}
