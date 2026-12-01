//! Headless Rune runtime tests (no GPU, no window): the demo tree renders,
//! and a real drag-selection travels through Rune's selection events, the
//! source locator and the overlap check into a Fork request.

use burrow_protocol::ClientMsg;
use burrow_ui::{State, demo, view};
use rune::{Env, Runtime};

fn runtime() -> Runtime<State> {
    runtime_sized((1280.0, 800.0))
}

fn runtime_sized(size: (f32, f32)) -> Runtime<State> {
    let mut s = State::default();
    demo::load(&mut s);
    let mut rt = Runtime::new(
        s,
        view,
        size,
        Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt
}

/// Rect of the first laid-out text element whose text contains `needle`.
fn text_rect(rt: &Runtime<State>, needle: &str) -> [f32; 4] {
    rt.elements()
        .into_iter()
        .find(|e| e.text.as_deref().is_some_and(|t| t.contains(needle)))
        .unwrap_or_else(|| panic!("no element with text {needle:?}"))
        .rect
}

fn drag(rt: &mut Runtime<State>, from: (f32, f32), to: (f32, f32)) {
    rt.pointer_down(from.0, from.1);
    rt.frame(1.0 / 60.0);
    for i in 1..=8 {
        let t = i as f32 / 8.0;
        rt.pointer_move(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(to.0, to.1);
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
}

#[test]
fn demo_renders_every_highlight_and_card() {
    let rt = runtime();
    for child in ["c-done", "c-read", "c-running", "c-needs", "c-error"] {
        assert!(
            rt.find(&format!("card-{child}")).is_some(),
            "card for {child}"
        );
    }
    assert!(
        rt.find("md-m-reply").is_some(),
        "the reply is rendered as Markdown"
    );
    assert!(rt.find("branch-toolbar").is_none());
    assert!(rt.find("up").is_none(), "root has no Up button");
}

#[test]
fn drag_selection_maps_to_source_and_offers_branch() {
    let mut rt = runtime();
    // Select the start of "Fork points are computed at click time, ...",
    // left of the running highlight.
    let r = text_rect(&rt, "Fork points are");
    let y = r[1] + 10.0;
    drag(&mut rt, (r[0] + 1.0, y), (r[0] + 90.0, y));
    let sel = rt
        .state
        .selection
        .clone()
        .unwrap_or_else(|| panic!("no selection; hint = {:?}", rt.state.selection_hint));
    assert_eq!(
        &demo::REPLY[sel.start..sel.end],
        sel.quote,
        "offsets index the Markdown source"
    );
    assert!(sel.quote.contains("points"), "selected {:?}", sel.quote);
    assert!(
        sel.end <= demo::REPLY.find("computed at click time").unwrap(),
        "stops before the highlight"
    );
    // The floating toolbar appears; Explain this sends the fork at once.
    assert!(rt.find("branch-btn").is_some(), "Branch button shown");
    let (x, y) = rt.find("explain-btn").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1.0 / 60.0);
    let sent: Vec<ClientMsg> = rt
        .state
        .outbox
        .iter()
        .map(|j| {
            serde_json::from_str::<burrow_protocol::ClientEnvelope>(j)
                .unwrap()
                .msg
        })
        .collect();
    match sent.last() {
        Some(ClientMsg::Fork {
            parent,
            message_uuid,
            quote,
            text,
            ..
        }) => {
            assert_eq!(parent, "root");
            assert_eq!(message_uuid, "m-reply");
            assert_eq!(quote, &sel.quote);
            assert_eq!(text, burrow_protocol::EXPLAIN_THIS);
        }
        other => panic!("expected a Fork, got {other:?}"),
    }
}

#[test]
fn selection_over_an_existing_highlight_flashes_it() {
    let mut rt = runtime();
    // The whole first line of "The PR moves session storage to SQLite ...".
    let r = text_rect(&rt, "moves session storage");
    let y = r[1] + 10.0;
    drag(&mut rt, (r[0] + 1.0, y), (r[0] + r[2] - 2.0, y));
    assert!(
        rt.state.selection.is_none(),
        "no Branch button over an existing highlight"
    );
    assert_eq!(
        rt.state.flash.as_ref().map(|(c, _)| c.as_str()),
        Some("c-read")
    );
}

fn sent(rt: &Runtime<State>) -> Vec<ClientMsg> {
    rt.state
        .outbox
        .iter()
        .map(|j| {
            serde_json::from_str::<burrow_protocol::ClientEnvelope>(j)
                .unwrap()
                .msg
        })
        .collect()
}

fn click(rt: &mut Runtime<State>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key:?}"));
    click_at(rt, x, y);
}

fn click_at(rt: &mut Runtime<State>, x: f32, y: f32) {
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
}

#[test]
fn clicking_a_highlight_opens_its_thread() {
    let mut rt = runtime();
    // Inside "SQLite" (the done & read highlight), not on its edge.
    let r = text_rect(&rt, "moves session storage");
    let (x, y) = rt.find("hl-c-read").expect("highlight is laid out");
    assert!(
        x > r[0] && x < r[0] + r[2],
        "highlight centre inside the paragraph"
    );
    click_at(&mut rt, x, y);
    assert_eq!(rt.state.focused(), Some("c-read"));
    assert_eq!(
        rt.state.split_parent.as_deref(),
        Some("root"),
        "split layout by default"
    );
    assert!(sent(&rt).contains(&ClientMsg::OpenThread {
        thread: "c-read".into()
    }));
    // Plain text next to it does not navigate.
    let mut rt = runtime();
    let r = text_rect(&rt, "moves session storage");
    click_at(&mut rt, r[0] + 3.0, r[1] + 10.0);
    assert_eq!(rt.state.focused(), Some("root"));
}

#[test]
fn checkpoint_branch_from_the_composer() {
    let mut rt = runtime();
    click(&mut rt, "checkpoint");
    assert_eq!(
        rt.state.branch,
        Some(burrow_ui::PendingBranch::Checkpoint {
            parent: "root".into()
        })
    );
    rt.update(|s, _| s.composer = rune::TextEdit::new("Now the migration plan"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::Checkpoint {
            parent: "root".into(),
            at: None,
            text: "Now the migration plan".into()
        })
    );
    assert!(rt.state.branch.is_none());
}

#[test]
fn checkpoint_chips_open_their_branch() {
    let mut rt = runtime();
    assert!(
        rt.find("checkpoints-m-reply").is_some(),
        "branch point after the reply"
    );
    click(&mut rt, "hl-c-cp-done");
    assert_eq!(rt.state.focused(), Some("c-cp-done"));
    assert!(rt.find("pinned-quote").is_some());
}

#[test]
fn ask_user_question_form_answers_with_updated_input() {
    let mut rt = runtime_sized((1280.0, 1200.0));
    let mut t = rt.state.model.thread("root").unwrap().clone();
    t.state = burrow_protocol::ThreadState::NeedsInput;
    t.pending = Some(burrow_protocol::PermissionRequest {
        id: "q1".into(),
        tool: "AskUserQuestion".into(),
        input: serde_json::json!({"questions": [{"question": "Which option?", "header": "Pick",
            "options": [{"label": "A", "description": "first"}, {"label": "B", "description": "second"}],
            "multiSelect": false}]}),
        summary: "AskUserQuestion".into(),
        is_question: true,
    });
    rt.update(move |s, _| {
        s.model.threads.insert("root".into(), t);
    });
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    click(&mut rt, "q0-B");
    click(&mut rt, "q-submit");
    match sent(&rt).last() {
        Some(ClientMsg::AnswerPermission {
            req_id,
            allow,
            updated_input: Some(input),
            ..
        }) => {
            assert_eq!(req_id, "q1");
            assert!(allow);
            assert_eq!(input["answers"]["Which option?"], "B");
            assert!(input["questions"].is_array(), "original input kept");
        }
        other => panic!("expected an answer, got {other:?}"),
    }
}

#[test]
fn trees_are_collapsed_until_toggled() {
    let mut rt = runtime();
    assert!(rt.find("tree-root").is_some());
    assert!(rt.find("tree-c-done").is_none(), "collapsed by default");
    click(&mut rt, "toggle-root");
    assert!(rt.find("tree-c-done").is_some());
}

#[test]
fn phone_layout_uses_a_drawer() {
    let mut rt = runtime_sized((390.0, 800.0));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("right-bar").is_none(), "no right bar on a phone");
    assert!(rt.find("left-bar").is_none());
    click(&mut rt, "menu");
    assert!(rt.find("left-bar").is_some(), "drawer open");
    // A highlight tap opens the child full screen.
    let mut rt = runtime_sized((390.0, 800.0));
    rt.frame(1.0 / 60.0);
    // Scroll to the top of the reply, where the highlight is.
    rt.wheel(200.0, 300.0, 5000.0);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    let (x, y) = rt.find("hl-c-read").unwrap();
    click_at(&mut rt, x, y);
    assert_eq!(rt.state.focused(), Some("c-read"));
    assert!(rt.state.split_parent.is_none());
}

#[test]
fn right_bar_follows_the_conversation_scroll() {
    // Short window: neither the conversation nor the cards fit.
    let mut rt = runtime_sized((1280.0, 420.0));
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    let card_y = |rt: &Runtime<State>| rt.find("card-c-cp-done").map(|p| p.1).unwrap();
    let prompt_y = |rt: &Runtime<State>| rt.find("md-m-prompt").map(|p| p.1).unwrap();
    let settle = |rt: &mut Runtime<State>| {
        for _ in 0..90 {
            rt.frame(1.0 / 60.0);
        }
    };
    // Scroll the conversation to its top, then to its bottom.
    rt.wheel(600.0, 200.0, 5000.0);
    settle(&mut rt);
    let (p_top, c_top) = (prompt_y(&rt), card_y(&rt));
    rt.wheel(600.0, 200.0, -5000.0);
    settle(&mut rt);
    let (p_bottom, c_bottom) = (prompt_y(&rt), card_y(&rt));
    eprintln!("prompt {p_top} -> {p_bottom}, card {c_top} -> {c_bottom}");
    assert!(p_bottom < p_top - 100.0, "the conversation scrolled down");
    assert!(
        c_bottom < c_top - 50.0,
        "the bar followed: later cards came into view ({c_top} -> {c_bottom})"
    );
}

#[test]
fn projects_and_filter_in_the_left_bar() {
    let mut rt = runtime();
    // The focused tree's project is open.
    assert!(rt.find("project-/home/me/project").is_some());
    assert!(rt.find("tree-root").is_some());
    // Closing it hides its trees; opening shows them again.
    click(&mut rt, "project-/home/me/project");
    assert!(rt.find("tree-root").is_none());
    click(&mut rt, "project-/home/me/project");
    assert!(rt.find("tree-root").is_some());
    // The filter searches titles and branch questions across projects.
    rt.update(|s, _| s.tree_filter = rune::TextEdit::new("torn write"));
    rt.frame(1.0 / 60.0);
    assert!(
        rt.find("tree-root").is_some(),
        "a branch question matches its tree"
    );
    rt.update(|s, _| s.tree_filter = rune::TextEdit::new("no such session"));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("tree-root").is_none());
}

#[test]
fn model_and_effort_picker() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    click(&mut rt, "model");
    assert!(rt.find("model-menu").is_some());
    click(&mut rt, "model-claude-opus-5-5");
    click(&mut rt, "effort-xhigh");
    let msgs = sent(&rt);
    assert!(msgs.contains(&ClientMsg::SetModel {
        thread: "root".into(),
        model: Some("claude-opus-5-5".into())
    }));
    assert!(msgs.contains(&ClientMsg::SetEffort {
        thread: "root".into(),
        effort: Some("xhigh".into())
    }));
    click(&mut rt, "model-done");
    assert!(rt.find("model-menu").is_none());
}

#[test]
fn editing_a_prompt_sends_a_branch_and_keeps_the_original() {
    let mut rt = runtime();
    // The demo root's only prompt is its first: editing starts a new session.
    let (x, y) = rt.find("md-m-prompt").unwrap();
    rt.pointer_move(x, y);
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(rt.state.hover_msg.as_deref(), Some("m-prompt"));
    click(&mut rt, "edit-m-prompt");
    assert!(rt.find("editor").is_some(), "inline editor open");
    assert_eq!(
        rt.state.edit_text.text,
        "Review this PR, give me the main aspects"
    );
    rt.update(|s, _| s.edit_text = rune::TextEdit::new("Review it, but only the parser"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "edit-send");
    match sent(&rt).last() {
        Some(ClientMsg::NewSession { cwd, text, .. }) => {
            assert_eq!(cwd, "/home/me/project");
            assert_eq!(text, "Review it, but only the parser");
        }
        other => panic!("expected a new session, got {other:?}"),
    }
    assert!(rt.state.editing.is_none());
    assert!(rt.find("md-m-prompt").is_some(), "the original stays");
}

#[test]
fn links_open_in_the_browser() {
    let mut rt = runtime();
    rt.update(|s, _| {
        let mut msgs = burrow_ui::demo::messages();
        msgs[1].markdown = "See [the docs](https://example.com/docs) for more.".into();
        s.model
            .apply_event(&burrow_protocol::ServerEvent::Transcript {
                thread: "root".into(),
                messages: msgs,
            });
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    let r = text_rect(&rt, "See the docs");
    // "the docs" starts after "See ".
    click_at(&mut rt, r[0] + 50.0, r[1] + r[3] / 2.0);
    let urls = rt.take_url_requests();
    assert_eq!(urls.len(), 1, "{urls:?}");
    assert!(format!("{:?}", urls[0]).contains("https://example.com/docs"));
}
