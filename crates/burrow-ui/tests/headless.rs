//! Headless Rune runtime tests (no GPU, no window): the demo tree renders,
//! and a real drag-selection travels through Rune's selection events, the
//! source locator and the overlap check into a Fork request.

use burrow_protocol::{ClientMsg, MessageKind, Role, ServerEvent};
use burrow_ui::images::Pic;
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
}

/// A session's Up, where a branch has it, goes to the overview.
#[test]
fn up_on_a_session_shows_the_overview() {
    let mut rt = runtime();
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.focused(), Some("root"));
    click(&mut rt, "up");
    settle(&mut rt);
    assert_eq!(rt.state.focused(), None);
    assert!(rt.state.overview_shows());
}

/// A prompt's bubble holds all of it: a code block whose long lines wrap
/// once the bubble reaches its width stays inside, and a short prompt
/// still gets a small bubble.
#[test]
fn prompt_bubbles_fit_their_text() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    let long = "Nested ones don't:\n\n```\nSuggested reading order:\n\n1. control_server.py (the largest change)\n   - One owner: a single manager thread now builds pipelines, processes chunks and cleans up. The gRPC handlers only send it commands and wait for the result.\n   - Pipeline identity: each pipeline gets a numbered ID. Stale chunks, cleanups and aborts that belong to an older pipeline are rejected or ignored.\n```";
    // The bubble (the Markdown's parent) and the bottom of its lowest text.
    let measure = |rt: &mut Runtime<State>, prompt: &str| {
        let mut uuid = String::new();
        rt.update(|s, _| {
            let mut messages = s.model.transcript("root").unwrap().messages().to_vec();
            let message = messages
                .iter_mut()
                .find(|m| m.role == burrow_protocol::Role::User)
                .unwrap();
            message.markdown = prompt.into();
            uuid.clone_from(&message.uuid);
            s.model
                .apply_event(&burrow_protocol::ServerEvent::Transcript {
                    thread: "root".into(),
                    messages,
                });
        });
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let key = format!("md-{uuid}");
        let els = rt.elements();
        let md = els
            .iter()
            .find(|e| e.key.as_deref() == Some(key.as_str()))
            .unwrap();
        let parent = md.path.rsplit_once('/').unwrap().0;
        let bubble = els.iter().find(|e| e.path == parent).unwrap().rect;
        let text_bottom = els
            .iter()
            .filter(|e| e.path.starts_with(&md.path) && e.text.is_some())
            .map(|e| e.rect[1] + e.rect[3])
            .fold(0.0f32, f32::max);
        (bubble, text_bottom)
    };
    let (bubble, text_bottom) = measure(&mut rt, long);
    assert!(
        text_bottom <= bubble[1] + bubble[3],
        "text ends at {text_bottom}, the bubble at {}",
        bubble[1] + bubble[3]
    );
    let (bubble, _) = measure(&mut rt, "Short question?");
    assert!(
        bubble[2] < 250.0,
        "a short prompt's bubble is {} wide",
        bubble[2]
    );
    // An attachment's path has no spaces to break at. Its text box is
    // clamped to the bubble either way, so the test looks at its lines: one
    // line meant the glyphs ran out of the bubble's right side.
    let path = "/home/vito/sonckv/.local/share/burrow/uploads/01M9AM593A32HBEYF4V2HADCFD/HANDOVER_synthetic_tracking_test.md";
    let (bubble, text_bottom) = measure(
        &mut rt,
        &format!("Attached files (read them with your tools):\n- {path}"),
    );
    assert!(text_bottom <= bubble[1] + bubble[3]);
    let height = |needle: &str| {
        rt.elements()
            .iter()
            .find(|e| e.text.as_deref().is_some_and(|t| t.contains(needle)))
            .unwrap()
            .rect[3]
    };
    let (line, wrapped) = (height("Attached files"), height(path));
    assert!(
        wrapped > 1.5 * line,
        "the path is {wrapped} tall, a line {line}: it did not wrap"
    );
}

fn put_list_reply(s: &mut State, doc: &str) {
    let mut messages = s.model.transcript("root").unwrap().messages().to_vec();
    messages
        .iter_mut()
        .find(|m| m.uuid == "m-reply")
        .unwrap()
        .markdown = doc.into();
    s.model
        .apply_event(&burrow_protocol::ServerEvent::Transcript {
            thread: "root".into(),
            messages,
        });
    // The demo's existing branches anchor in the replaced text.
    let ids: Vec<_> = s
        .model
        .threads()
        .filter(|t| {
            t.anchor
                .as_ref()
                .is_some_and(|a| a.message_uuid == "m-reply")
        })
        .map(|t| t.id.clone())
        .collect();
    for id in ids {
        edit_thread(s, &id, |t| {
            t.anchor.as_mut().unwrap().message_uuid = "elsewhere".into()
        });
    }
}

/// A tight numbered list with nested bullets and inline code, as replies
/// often are: whole items, and an item with its sublist, offer Branch.
#[test]
fn selections_over_tight_nested_lists_offer_branch() {
    let mut rt = runtime();
    let doc = "Suggested reading order:\n\n1. `control_server.py` (the largest change)\n   - **One owner**: a single manager thread now builds pipelines.\n   - Normal stop vs. fault: (`discard_pending=False`). A *processing* error cancels.\n   - Timeout: see [the docs](https://example.com) and `--cleanup-timeout`.\n2. Next file\n\nEnd.";
    rt.update(|s, _| {
        put_list_reply(s, doc);
    });
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    for (a, b, starts) in [
        (
            "the largest change",
            "One owner",
            "control_server.py` (the largest change)",
        ),
        ("One owner", "Normal stop", "One owner**"),
        ("Normal stop", "Timeout", "Normal stop"),
        ("Timeout", "Next file", "Timeout"),
    ] {
        let ra = text_rect(&rt, a);
        let rb = text_rect(&rt, b);
        drag(
            &mut rt,
            (ra[0] + 1.0, ra[1] + ra[3] / 2.0),
            (rb[0] + rb[2] - 2.0, rb[1] + rb[3] / 2.0),
        );
        let sel = rt
            .state
            .selection
            .clone()
            .unwrap_or_else(|| panic!("no selection for {a}..{b}"));
        assert!(sel.quote.starts_with(starts), "{a}..{b}: {:?}", sel.quote);
        assert!(rt.find("branch-btn").is_some(), "Branch for {a}..{b}");
        rt.pointer_down(5.0, 5.0);
        rt.pointer_up(5.0, 5.0);
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
    }
}

/// Rune writes the list items a selection covers as Markdown (`- `, `1. `,
/// `- [x] `); those selections must still map to the source and offer
/// Branch / Explain this.
#[test]
fn selections_over_whole_list_items_offer_branch() {
    let mut rt = runtime();
    let doc = "Intro para.\n\n- Bullet one\n- Bullet two\n\n1. First numbered\n2. Second numbered\n\n- Outer item\n  - Inner item\n\n- [ ] Task open\n- [x] Task done\n\nEnd para.";
    rt.update(|s, _| {
        put_list_reply(s, doc);
    });
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    for (a, b, quote) in [
        ("Bullet one", "Bullet one", "Bullet one"),
        ("Bullet one", "Bullet two", "Bullet one\n- Bullet two"),
        (
            "First numbered",
            "Second numbered",
            "First numbered\n2. Second numbered",
        ),
        ("Outer item", "Inner item", "Outer item\n  - Inner item"),
        ("Task open", "Task done", "Task open\n- [x] Task done"),
    ] {
        let ra = text_rect(&rt, a);
        let rb = text_rect(&rt, b);
        // From the start of one item's text to the end of another's: the
        // whole items, markers and all.
        drag(
            &mut rt,
            (ra[0] + 1.0, ra[1] + ra[3] / 2.0),
            (rb[0] + rb[2] - 2.0, rb[1] + rb[3] / 2.0),
        );
        let sel = rt
            .state
            .selection
            .clone()
            .unwrap_or_else(|| panic!("no selection for {a}..{b}"));
        assert_eq!(sel.quote, quote);
        assert!(rt.find("branch-btn").is_some(), "Branch for {a}..{b}");
        rt.pointer_down(5.0, 5.0);
        rt.pointer_up(5.0, 5.0);
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
    }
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
    // The floating toolbar appears; Branch opens the branch, Enter sends it.
    assert!(rt.find("explain-btn").is_none(), "no Explain this");
    click(&mut rt, "branch-btn");
    rt.update(|s, tx| {
        s.composer = rune::TextEdit::new("Why points?");
        s.submit(tx);
    });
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
            assert_eq!(text, "Why points?");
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

/// Comment takes any selected text, even over a highlight that can't be
/// branched again: the passage is marked in the text, a popover takes the
/// remark, and the composer shows it as a pill. Nothing is sent.
#[test]
fn comment_marks_the_passage_and_shows_a_pill() {
    let mut rt = runtime();
    let r = text_rect(&rt, "moves session storage");
    let y = r[1] + 10.0;
    drag(&mut rt, (r[0] + 1.0, y), (r[0] + r[2] - 2.0, y));
    assert!(rt.state.selection.is_none(), "no Branch over a highlight");
    assert!(rt.find("branch-btn").is_none());
    let quote = rt.state.selected_text.clone().expect("selected text");
    let before = rt.state.outbox.len();
    click(&mut rt, "comment-btn");
    assert!(rt.find("branch-toolbar").is_none(), "toolbar gone");
    assert!(rt.find("comment-popover").is_some(), "the popover opens");
    let c = rt.state.comments[0].clone();
    assert_eq!(c.quote, quote.trim());
    assert!(c.at.is_some(), "the passage is located in its message");
    assert!(
        rt.find(&format!("cm-{}", c.id)).is_some(),
        "marked in the text"
    );
    assert!(
        rt.find(&format!("comment-badge-{}", c.id)).is_some(),
        "badge in the margin"
    );
    rt.update(|s, _| s.comment_edit.as_mut().unwrap().text = rune::TextEdit::new("Why SQLite?"));
    click(&mut rt, "comment-done");
    assert!(rt.find("comment-popover").is_none());
    assert_eq!(rt.state.comments[0].remark, "Why SQLite?");
    assert!(
        rt.find(&format!("comment-pill-{}", c.id)).is_some(),
        "a pill in the composer"
    );
    assert_eq!(
        rt.state.composer.text, "",
        "the composer's text is left alone"
    );
    assert_eq!(rt.state.outbox.len(), before, "nothing sent");
}

/// The comments go out before the typed text: each passage quoted, its
/// remark under it; then they are gone.
#[test]
fn comments_are_sent_before_the_text() {
    let mut rt = runtime();
    select_reply(&mut rt);
    let quote = rt.state.selected_text.clone().unwrap();
    click(&mut rt, "comment-btn");
    rt.update(|s, _| s.comment_edit.as_mut().unwrap().text = rune::TextEdit::new("Is this right?"));
    click(&mut rt, "comment-done");
    rt.update(|s, _| s.composer = rune::TextEdit::new("And the rest looks fine."));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    match sent(&rt).last() {
        Some(ClientMsg::SendMessage { text, .. }) => assert_eq!(
            text,
            &format!(
                "{}\n\nIs this right?\n\nAnd the rest looks fine.",
                burrow_ui::quote_block(&quote)
            )
        ),
        other => panic!("expected a SendMessage, got {other:?}"),
    }
    assert!(rt.state.comments.is_empty());
    assert!(rt.find("comment-pills").is_none());
}

/// Comments alone can be sent; Escape on a fresh one drops it; a pill's ×
/// removes its comment; clicking the marked passage opens it again.
#[test]
fn comments_open_cancel_and_remove() {
    let mut rt = runtime();
    select_reply(&mut rt);
    click(&mut rt, "comment-btn");
    rt.key(rune::KeyEvent {
        key: rune::Key::Escape,
        mods: rune::Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.comments.is_empty(), "Escape drops a fresh comment");
    assert!(rt.find("comment-popover").is_none());

    select_reply(&mut rt);
    click(&mut rt, "comment-btn");
    click(&mut rt, "comment-done");
    let id = rt.state.comments[0].id;
    assert!(rt.find("send").is_some());
    // Clicking the marked passage opens its popover again.
    let (x, y) = rt.find(&format!("cm-{id}")).unwrap();
    click_at(&mut rt, x, y);
    assert_eq!(rt.state.comment_edit.as_ref().map(|e| e.id), Some(id));
    rt.key(rune::KeyEvent {
        key: rune::Key::Escape,
        mods: rune::Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.comments.len(), 1, "Escape keeps a saved comment");
    click(&mut rt, &format!("comment-pill-remove-{id}"));
    assert!(rt.state.comments.is_empty());
    assert!(rt.find(&format!("cm-{id}")).is_none(), "unmarked");
}

/// A thread's comments stay with its draft when another thread is shown.
#[test]
fn comments_stay_with_their_draft() {
    let mut rt = runtime();
    rt.update(|s, tx| s.open("root", tx));
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    select_reply(&mut rt);
    click(&mut rt, "comment-btn");
    click(&mut rt, "comment-done");
    rt.update(|s, tx| s.open_child("c-read", tx));
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.state.comments.is_empty());
    assert!(rt.find("comment-pills").is_none());
    rt.update(|s, tx| s.open("root", tx));
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(rt.state.comments.len(), 1, "back with the root's draft");
}

#[test]
fn quote_block_marks_every_line() {
    assert_eq!(
        burrow_ui::quote_block("  one\n\ntwo  \n"),
        "> one\n>\n> two"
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

/// Adds or replaces a thread, as the daemon's `ThreadUpdated` does.
fn put_thread(s: &mut State, t: burrow_protocol::Thread) {
    s.model
        .apply_event(&burrow_protocol::ServerEvent::ThreadUpdated { thread: t });
}

/// Changes a thread, as a `ThreadUpdated` from the daemon would.
fn edit_thread(s: &mut State, id: &str, f: impl FnOnce(&mut burrow_protocol::Thread)) {
    let mut t = s.model.thread(id).unwrap().clone();
    f(&mut t);
    put_thread(s, t);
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
            parent: "root".into(),
            at: None,
        })
    );
    rt.update(|s, _| s.composer = rune::TextEdit::new("Now the migration plan"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::Checkpoint {
            attachments: Vec::new(),
            parent: "root".into(),
            at: None,
            text: "Now the migration plan".into(),
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
    );
    assert!(rt.state.branch.is_none());
}

#[test]
fn branch_from_an_earlier_reply() {
    let mut rt = runtime();
    // A later turn: the first reply keeps its branch icon.
    rt.update(|s, _| {
        let mut msgs = demo::messages();
        let mut more = demo::messages();
        more[0].uuid = "m-prompt-2".into();
        more[1].uuid = "m-reply-2".into();
        more[1].markdown = "Done.".into();
        for m in &mut more {
            m.turn = 1;
        }
        msgs.extend(more);
        s.model.apply_event(&ServerEvent::Transcript {
            thread: "root".into(),
            messages: msgs,
        });
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("fork-m-reply-2").is_some());
    click(&mut rt, "fork-m-reply");
    rt.update(|s, _| s.composer = rune::TextEdit::new("Another way"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::Checkpoint {
            attachments: Vec::new(),
            parent: "root".into(),
            at: Some("m-reply".into()),
            text: "Another way".into(),
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
    );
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

/// A turn cut short in its tool steps (the agent ran out of quota) still
/// shows its checkpoint branches, after the folded steps: else the only
/// way to them is the sidebar, which the phone layout hasn't got.
#[test]
fn checkpoint_chips_follow_a_turn_cut_short() {
    use burrow_protocol::{MessageKind, Role};
    let mut rt = runtime();
    let mut call = demo::messages()[1].clone();
    call.uuid = "m-call".into();
    call.kind = MessageKind::ToolUse {
        tool_use_id: "tu-1".into(),
        name: "Bash".into(),
        detail: None,
        files: Vec::new(),
        line: None,
    };
    call.markdown = "Bash: make render".into();
    let mut out = demo::messages()[1].clone();
    out.uuid = "m-out".into();
    out.role = Role::User;
    out.kind = MessageKind::ToolResult {
        tool_use_id: "tu-1".into(),
        is_error: false,
        line: None,
    };
    out.markdown = String::new();
    server(
        &mut rt,
        ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![call, out],
        },
    );
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        rt.find("checkpoints-m-out").is_some(),
        "branch point after the steps the turn ended in"
    );
    click(&mut rt, "hl-c-cp-done");
    assert_eq!(rt.state.focused(), Some("c-cp-done"));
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
        detail: None,
        is_question: true,
        // What the agent says about them (Copilot's `ask_user` message).
        context: burrow_protocol::PermissionContext {
            intention: Some("Two choices before I start.".into()),
            ..Default::default()
        },
    });
    rt.update(move |s, _| {
        put_thread(s, t);
    });
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref() == Some("Two choices before I start.")),
        "the card shows the agent's message"
    );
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

/// Questions a reply asks without waiting (Codex's async questions): their
/// options are buttons under the reply that send the option.
#[test]
fn reply_question_options_send_the_option() {
    let mut rt = runtime_sized((1280.0, 1200.0));
    rt.update(|s, _| {
        let mut messages = s.model.transcript("root").unwrap().messages().to_vec();
        let last = messages
            .iter_mut()
            .rev()
            .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
            .unwrap();
        last.questions = vec![
            burrow_protocol::ReplyQuestion {
                title: "Which design first?".into(),
                options: vec!["Front pad".into(), "Both sides".into()],
            },
            burrow_protocol::ReplyQuestion {
                title: "What is your bed size?".into(),
                options: Vec::new(),
            },
        ];
        s.model
            .apply_event(&burrow_protocol::ServerEvent::Transcript {
                thread: "root".into(),
                messages,
            });
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("reply-q0-0").is_some(), "the first option shows");
    click(&mut rt, "reply-q0-1");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SendMessage {
            refine: false,
            attachments: Vec::new(),
            thread: "root".into(),
            text: "Both sides".into()
        })
    );
}

/// A permission card shows what the call is for and the Assisted review's
/// verdict, and unfolds to the whole command.
#[test]
fn permission_card_shows_the_review_and_unfolds_the_command() {
    let mut rt = runtime_sized((1280.0, 1200.0));
    let mut t = rt.state.model.thread("root").unwrap().clone();
    t.state = burrow_protocol::ThreadState::NeedsInput;
    t.pending = Some(burrow_protocol::PermissionRequest {
        id: "p1".into(),
        tool: "bash".into(),
        input: serde_json::json!({"command": "ls\nrm -rf /opt/x"}),
        summary: "bash: ls".into(),
        detail: Some("ls\nrm -rf /opt/x".into()),
        is_question: false,
        context: burrow_protocol::PermissionContext {
            intention: Some("Clean up the test folder".into()),
            reason: Some("Path permission needed: /opt/x".into()),
            review: Some(burrow_protocol::PermissionReview {
                approve: false,
                rationale: "Recursive deletion may destroy data.".into(),
                model: Some("gpt-6-luna".into()),
            }),
        },
    });
    rt.update(move |s, _| put_thread(s, t));
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    let has = |rt: &Runtime<State>, needle: &str| {
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.contains(needle)))
    };
    for needle in [
        "Clean up the test folder",
        "Path permission needed: /opt/x",
        "needs your approval",
        "Recursive deletion may destroy data.",
    ] {
        assert!(has(&rt, needle), "card shows {needle:?}");
    }
    assert!(has(&rt, "Claude wants to run a tool"));
    assert!(!has(&rt, "rm -rf /opt/x"), "folded to the summary");
    click(&mut rt, "perm-call");
    assert!(has(&rt, "rm -rf /opt/x"), "unfolded to the whole command");
    click(&mut rt, "perm-call");
    assert!(!has(&rt, "rm -rf /opt/x"));
    rt.update(|s, _| {
        let mut t = s.model.thread("root").unwrap().clone();
        t.backend = burrow_protocol::backends::CODEX.into();
        put_thread(s, t);
    });
    rt.frame(1.0 / 60.0);
    assert!(has(&rt, "Codex wants to run a tool"));
    assert!(!has(&rt, "Claude wants to run a tool"));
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

/// A pasted wall of text scrolls inside the composer instead of pushing it
/// off screen; past that size it can be maximized, until sent.
#[test]
fn a_long_prompt_scrolls_and_can_be_maximized() {
    let mut rt = runtime_sized((1280.0, 800.0));
    let rect = |rt: &Runtime<State>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?}"))
            .rect
    };
    let settle = |rt: &mut Runtime<State>| {
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
    };
    rt.update(|s, _| s.composer = rune::TextEdit::new("A short one"));
    settle(&mut rt);
    assert!(rt.find("composer-max").is_none(), "nothing to maximize yet");

    let settle_long = |rt: &mut Runtime<State>| {
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
    };
    // Read up the conversation first.
    rt.wheel(600.0, 200.0, 5000.0);
    settle_long(&mut rt);

    let long = (0..200)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    rt.update(|s, _| s.composer = rune::TextEdit::new(long.clone()));
    settle(&mut rt);
    let field = rect(&rt, "composer-scroll");
    assert!(
        field[3] <= 800.0 * 0.4 + 0.5,
        "capped at 40% of the window: {field:?}"
    );
    let composer = rect(&rt, "composer");
    assert!(
        composer[1] + composer[3] <= 800.5,
        "the composer stays on screen: {composer:?}"
    );
    let panes = rect(&rt, "center");
    assert!(
        composer[1] > panes[1] + 200.0,
        "the conversation keeps its room"
    );

    let prompt_y = rt.find("md-m-prompt").map(|p| p.1);
    click(&mut rt, "composer-max");
    settle_long(&mut rt);
    let field = rect(&rt, "composer-scroll");
    assert!(
        field[3] > 800.0 * 0.6,
        "maximized, the field fills the centre: {field:?}"
    );
    let composer = rect(&rt, "composer");
    assert!(
        composer[1] + composer[3] <= 800.5,
        "still on screen: {composer:?}"
    );

    // Restored, the conversation is where it was.
    click(&mut rt, "composer-max");
    settle_long(&mut rt);
    assert_eq!(rt.find("md-m-prompt").map(|p| p.1), prompt_y);
    click(&mut rt, "composer-max");
    settle_long(&mut rt);

    click(&mut rt, "send");
    assert!(!rt.state.composer_max, "sending restores the composer");
    assert!(matches!(sent(&rt).last(), Some(ClientMsg::SendMessage { text, .. }) if *text == long));
}

#[test]
fn sending_a_message_shows_the_end_of_the_conversation() {
    // Short window: the conversation doesn't fit.
    let mut rt = runtime_sized((1280.0, 420.0));
    let settle = |rt: &mut Runtime<State>| {
        for _ in 0..90 {
            rt.frame(1.0 / 60.0);
        }
    };
    let prompt_y = |rt: &Runtime<State>| rt.find("md-m-prompt").map(|p| p.1).unwrap();
    // Read at the top, then send.
    rt.wheel(600.0, 200.0, 5000.0);
    settle(&mut rt);
    let at_top = prompt_y(&rt);
    rt.update(|s, _| s.composer = rune::TextEdit::new("And the tests?"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    settle(&mut rt);
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SendMessage {
            refine: false,
            attachments: Vec::new(),
            thread: "root".into(),
            text: "And the tests?".into()
        })
    );
    let after = prompt_y(&rt);
    assert!(
        after < at_top - 100.0,
        "the view went to the end ({at_top} -> {after})"
    );
}

/// The demo with topics (`demo::load_topics`), the root's tree in "storage".
fn topic_runtime(size: (f32, f32)) -> Runtime<State> {
    let mut rt = runtime_sized(size);
    rt.update(|s, _| demo::load_topics(s));
    settle(&mut rt);
    rt
}

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
}

#[test]
fn topics_and_filter_in_the_left_bar() {
    let mut rt = topic_runtime((1280.0, 1400.0));
    // Open, with the latest three sessions; "Show all" has the rest.
    assert!(rt.find("tree-root").is_some() && rt.find("tree-v3").is_some());
    assert!(rt.find("tree-v4").is_none());
    click(&mut rt, "more-voice");
    assert!(rt.find("tree-v4").is_some());
    // A press on the topic folds it.
    click(&mut rt, "topic-voice");
    assert!(rt.find("tree-v1").is_none() && rt.find("tree-root").is_some());
    // Imported sessions start folded, quiet topics behind their heading.
    assert!(rt.find("topic-imported").is_some() && rt.find("tree-i1").is_none());
    assert!(rt.find("topic-taxes").is_none());
    click(&mut rt, "quiet-toggle");
    assert!(rt.find("topic-taxes").is_some());
    // The filter searches titles and branch questions across topics.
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
fn the_overview_shows_the_topics_and_opens_sessions() {
    let mut rt = topic_runtime((1600.0, 1000.0));
    rt.update(|s, tx| {
        s.open("root", tx);
        s.composer = rune::TextEdit::new("half a thought");
    });
    click(&mut rt, "overview-open");
    settle(&mut rt);
    for key in ["panel-storage", "panel-voice", "panel-empty", "panel-loose"] {
        assert!(rt.find(key).is_some(), "{key}");
    }
    assert!(rt.find("composer-input").is_none());
    // Waiting on the user: first, at the top left.
    let at = |rt: &Runtime<State>, key: &str| rt.find(key).unwrap();
    assert!(at(&rt, "panel-storage").0 < at(&rt, "panel-voice").0);
    // The thread on screen before was closed on the daemon.
    assert!(
        sent(&rt)
            .iter()
            .any(|m| matches!(m, ClientMsg::CloseThread { thread } if thread == "root"))
    );
    // Quiet topics are pills that open into panels.
    assert!(rt.find("panel-taxes").is_none());
    click(&mut rt, "quiet-taxes");
    settle(&mut rt);
    assert!(rt.find("panel-taxes").is_some());
    // A session opens; going back to the first finds its draft.
    click(&mut rt, "session-v2");
    assert_eq!(rt.state.nav.focus.as_deref(), Some("v2"));
    assert!(rt.find("overview").is_none());
    rt.update(|s, tx| s.open("root", tx));
    assert_eq!(rt.state.composer.text, "half a thought");
}

/// The loose sessions read down the leftmost column first, then the next.
#[test]
fn loose_sessions_read_down_the_columns() {
    let mut rt = topic_runtime((1600.0, 1600.0));
    rt.update(|s, _| {
        s.show_overview();
        let mut t = s.model.thread("l1").unwrap().clone();
        // All after the demo's own loose ones, the latest first.
        for i in 0..7 {
            t.id = format!("n{i}");
            t.tree_id = t.id.clone();
            t.updated_at += if i == 0 { 5 * 3_600_000 } else { -60_000 };
            s.model
                .apply_event(&ServerEvent::ThreadUpdated { thread: t.clone() });
        }
    });
    settle(&mut rt);
    let at: Vec<_> = (0..7)
        .map(|i| rt.find(&format!("session-n{i}")).unwrap())
        .collect();
    for (i, w) in at.windows(2).enumerate() {
        let below = w[1].0 == w[0].0 && w[1].1 > w[0].1;
        let next_column = w[1].0 > w[0].0 && w[1].1 == at[0].1;
        assert!(below || next_column, "n{i}: {at:?}");
    }
    assert!(at[1].0 == at[0].0 && at[6].0 > at[0].0, "{at:?}");
}

/// Threads that wait on the user get a section between the hot topics and
/// the earlier ones; Done takes a guess off it, an open prompt stays.
#[test]
fn the_overview_lists_what_waits_on_the_user() {
    let mut rt = topic_runtime((1600.0, 1600.0));
    rt.update(|s, _| {
        s.show_overview();
        for (id, why) in [("h1", Some("answer three questions")), ("v2", None)] {
            let mut t = s.model.thread(id).unwrap().clone();
            t.waiting = why.map(Into::into);
            if why.is_none() {
                t.state = burrow_protocol::ThreadState::NeedsInput;
            }
            s.model.apply_event(&ServerEvent::ThreadUpdated { thread: t });
        }
    });
    settle(&mut rt);
    let at = |rt: &Runtime<State>, key: &str| rt.find(key).unwrap_or_else(|| panic!("{key}"));
    let (list, waits) = (at(&rt, "waiting"), at(&rt, "waiting-h1"));
    assert!(at(&rt, "panel-voice").1 < list.1 && list.1 < at(&rt, "earlier-heating").1);
    assert!(rt.find("waiting-v2").is_some() && rt.find("waiting-done-v2").is_none());
    assert!(waits.1 > list.1);
    click(&mut rt, "waiting-done-h1");
    assert!(sent(&rt).contains(&ClientMsg::DismissWaiting {
        thread: "h1".into()
    }));
    // Once the daemon has it, it's gone.
    rt.update(|s, _| {
        let mut t = s.model.thread("h1").unwrap().clone();
        t.waiting = None;
        s.model.apply_event(&ServerEvent::ThreadUpdated { thread: t });
    });
    settle(&mut rt);
    assert!(rt.find("waiting-h1").is_none());
    click(&mut rt, "waiting-v2");
    assert_eq!(rt.state.nav.focus.as_deref(), Some("v2"));
}

/// Topics the user isn't in these days are a line each; it opens in place.
#[test]
fn earlier_topics_are_one_line_each() {
    let mut rt = topic_runtime((1600.0, 1600.0));
    rt.update(|s, _| s.show_overview());
    settle(&mut rt);
    let at = |rt: &Runtime<State>, key: &str| rt.find(key).unwrap_or_else(|| panic!("{key}"));
    // Hot ones read across by recency: made just now, 2, 3 and 30 hours ago.
    let hot = ["panel-empty", "panel-storage", "panel-voice"].map(|k| at(&rt, k).0);
    assert!(hot[0] < hot[1] && hot[1] < hot[2], "{hot:?}");
    assert!(at(&rt, "panel-garden").1 > at(&rt, "panel-empty").1);
    assert!(at(&rt, "earlier-heating").1 < at(&rt, "earlier-wiki").1);
    assert!(rt.find("panel-heating").is_none());
    // Folded in the left bar as well.
    assert!(rt.find("topic-heating").is_some() && rt.find("tree-h1").is_none());
    click(&mut rt, "earlier-heating");
    settle(&mut rt);
    assert!(rt.find("session-h1").is_some() && rt.find("earlier-heating").is_none());
    click(&mut rt, "fold-heating");
    settle(&mut rt);
    assert!(rt.find("earlier-heating").is_some());
}

/// Each status line opens its session; the daemon hears when the overview
/// opens and closes, so it writes them only then.
#[test]
fn the_overview_shows_statuses_while_it_is_open() {
    let mut rt = topic_runtime((1600.0, 1400.0));
    rt.poll = burrow_ui::spec().poll;
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::TOPIC_STATUS.into())
    });
    let watched = |rt: &Runtime<State>| -> Vec<bool> {
        sent(rt)
            .iter()
            .filter_map(|m| match m {
                ClientMsg::WatchStatuses { on } => Some(*on),
                _ => None,
            })
            .collect()
    };
    rt.update(|s, _| s.show_overview());
    settle(&mut rt);
    assert_eq!(watched(&rt), [true]);
    for key in ["status-storage-2", "status-voice-0"] {
        assert!(rt.find(key).is_some(), "{key}");
    }
    // The briefs say it; no strip of their lines over them.
    assert!(rt.find("glance").is_none());
    assert!(rt.find("status-empty").is_none());
    // A search is about sessions: the lines make room.
    rt.update(|s, _| s.overview_filter = rune::TextEdit::new("voice"));
    settle(&mut rt);
    assert!(rt.find("status-voice").is_none());
    rt.update(|s, _| s.overview_filter.clear());
    settle(&mut rt);
    click(&mut rt, "status-voice-0");
    settle(&mut rt);
    assert_eq!(rt.state.nav.focus.as_deref(), Some("v1"));
    assert_eq!(watched(&rt), [true, false]);
    // A new connection knows nothing yet.
    rt.update(|s, _| s.show_overview());
    settle(&mut rt);
    rt.update(|s, _| {
        s.disconnected();
        s.model.connected = true;
    });
    settle(&mut rt);
    assert_eq!(watched(&rt), [true, false, true, true]);
}

#[test]
fn the_overview_search_filters_topics_and_sessions() {
    let mut rt = topic_runtime((1600.0, 1000.0));
    let key = |rt: &mut Runtime<State>, key: rune::Key, mods: rune::Mods| {
        rt.key(rune::KeyEvent { key, mods });
        settle(rt);
    };
    let ctrl_shift = rune::Mods {
        ctrl: true,
        shift: true,
        ..Default::default()
    };
    // The shortcut puts the cursor in the search, even from a thread.
    rt.update(|s, tx| s.open("root", tx));
    settle(&mut rt);
    click(&mut rt, "composer-input");
    key(&mut rt, rune::Key::Text("o".into()), ctrl_shift);
    assert!(rt.find("overview").is_some());
    for c in "wake".chars() {
        key(
            &mut rt,
            rune::Key::Text(c.to_string()),
            rune::Mods::default(),
        );
    }
    assert_eq!(rt.state.overview_filter.text, "wake");
    // Only the matching sessions, in the topics that hold them.
    assert!(rt.find("session-v2").is_some());
    for gone in ["session-v1", "panel-storage", "panel-loose", "panel-garden"] {
        assert!(rt.find(gone).is_none(), "{gone}");
    }
    // A topic's name finds all of it; the last answer line counts too.
    rt.update(|s, _| s.overview_filter = rune::TextEdit::new("voice"));
    settle(&mut rt);
    for k in ["session-v1", "session-v2", "session-v3", "session-v4"] {
        assert!(rt.find(k).is_some(), "{k}");
    }
    rt.update(|s, _| s.overview_filter = rune::TextEdit::new("braided"));
    settle(&mut rt);
    assert!(rt.find("session-l1").is_some() && rt.find("panel-voice").is_none());
    // Quiet topics are searched as well, as panels.
    rt.update(|s, _| s.overview_filter = rune::TextEdit::new("receipts"));
    settle(&mut rt);
    assert!(rt.find("panel-taxes").is_some() && rt.find("quiet-taxes").is_none());
    rt.update(|s, _| s.overview_filter = rune::TextEdit::new("no such thing"));
    settle(&mut rt);
    assert!(rt.find("panel-voice").is_none() && rt.find("panel-loose").is_none());
    // Escape clears it; Enter opens the first match.
    click(&mut rt, "overview-search");
    key(&mut rt, rune::Key::Escape, rune::Mods::default());
    assert_eq!(rt.state.overview_filter.text, "");
    assert!(rt.find("panel-voice").is_some());
    rt.update(|s, _| s.overview_filter = rune::TextEdit::new("planting"));
    settle(&mut rt);
    click(&mut rt, "overview-search");
    key(&mut rt, rune::Key::Enter, rune::Mods::default());
    assert_eq!(rt.state.nav.focus.as_deref(), Some("g1"));
}

#[test]
fn a_thread_moves_to_a_topic_from_its_menu() {
    let mut rt = topic_runtime((1280.0, 1400.0));
    let move_to = |rt: &mut Runtime<State>, item: &str| {
        rt.update(|s, _| {
            s.thread_menu = Some(burrow_ui::ThreadMenu {
                thread: "l1".into(),
                at: (300.0, 200.0),
                kind: burrow_ui::MenuKind::Thread,
            })
        });
        settle(rt);
        click(rt, "menu-move");
        settle(rt);
        click(rt, item);
        settle(rt);
    };
    move_to(&mut rt, "menu-to-garden");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetTopic {
            thread: "l1".into(),
            topic: Some("garden".into())
        })
    );
    // Into a topic that isn't there yet: it asks for the name.
    move_to(&mut rt, "menu-to-new");
    assert!(rt.find("topic-name").is_some());
    rt.update(|s, _| s.topic_edit = rune::TextEdit::new("  Shopping "));
    click(&mut rt, "topic-save");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::CreateTopic {
            name: "Shopping".into(),
            threads: vec!["l1".into()]
        })
    );
    assert!(rt.state.overlay.is_none());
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
fn opencode_offers_its_models_levels() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            t.backend = "opencode".into();
            t.model = Some("github-copilot/claude-opus-5.5".into());
            t.effort = Some("high".into());
            t.efforts = Vec::new();
        })
    });
    click(&mut rt, "model");
    // No levels reported (yet, or the model has none): no effort row.
    assert!(rt.find("effort-default").is_none());
    assert!(rt.find("effort-high").is_none());
    // The model's variants, as its live session reported them.
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            t.efforts = ["none", "low", "high", "persistent"]
                .map(String::from)
                .to_vec()
        })
    });
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    assert!(chosen(&rt, "effort-high"));
    assert!(rt.find("effort-none").is_some());
    assert!(rt.find("effort-max").is_none(), "not this model's");
    text_rect(&rt, "Persistent");
    click(&mut rt, "effort-persistent");
    assert!(sent(&rt).contains(&ClientMsg::SetEffort {
        thread: "root".into(),
        effort: Some("persistent".into())
    }));
}

#[test]
fn the_model_picker_sets_the_permission_mode() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    click(&mut rt, "model");
    // The demo thread runs in auto mode.
    assert!(chosen(&rt, "permission-auto"));
    assert!(rt.find("permission-agent-plan").is_none(), "Copilot's only");
    // The choices scroll under the header when the window is short.
    let (x, y) = rt.find("model-menu-body").unwrap();
    rt.wheel(x, y, 5000.0);
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    let (_, done_y) = rt.find("model-done").unwrap();
    let (_, plan_y) = rt.find("permission-plan").unwrap();
    assert!(plan_y > done_y && plan_y < 1000.0, "in view: {plan_y}");
    click(&mut rt, "permission-plan");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetPermissionMode {
            thread: "root".into(),
            mode: Some("plan".into())
        })
    );
    click(&mut rt, "permission-inherit");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetPermissionMode {
            thread: "root".into(),
            mode: Some("inherit".into())
        })
    );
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
    // The new session shows at once; if the daemon refuses, the edit
    // comes back, and the original was never touched.
    assert!(rt.find("opening-prompt").is_some());
    let r = last_req(&rt);
    reply(
        &mut rt,
        ServerEvent::Error {
            req: Some(r),
            code: burrow_protocol::ErrorCode::Backend,
            message: "no claude".into(),
            thread: None,
        },
    );
    assert!(rt.find("editor").is_some(), "the edit comes back");
    assert!(
        rt.state
            .model
            .transcript("root")
            .and_then(|t| t.message("m-prompt"))
            .is_some(),
        "the original stays"
    );
    assert_eq!(rt.state.edit_text.text, "Review it, but only the parser");
    assert_eq!(rt.state.error.as_deref(), Some("no claude"));
}

/// Request id of the last message sent.
fn last_req(rt: &Runtime<State>) -> u64 {
    let j = rt.state.outbox.last().expect("something sent");
    serde_json::from_str::<burrow_protocol::ClientEnvelope>(j)
        .unwrap()
        .req
        .unwrap()
}

/// The daemon sends `event`.
fn reply(rt: &mut Runtime<State>, event: ServerEvent) {
    rt.update(|s, tx| {
        s.apply(&burrow_protocol::ServerMsg { seq: 1, event }, tx);
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
}

#[test]
fn a_new_session_opens_at_once_on_its_prompt() {
    let mut rt = runtime();
    rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
    rt.update(|s, _| s.composer = rune::TextEdit::new("Fix the parser"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    // Before any answer: the prompt and the waiting dots, not the old thread.
    assert!(rt.state.new_root.is_none());
    assert!(rt.find("opening-prompt").is_some());
    assert!(rt.find("opening-wait").is_some());
    assert!(rt.find("md-m-prompt").is_none());
    assert!(
        rt.find("right-bar").is_none(),
        "not the old thread's branches"
    );
    let r = last_req(&rt);
    // The daemon stores the thread, then answers once claude runs.
    let mut t = rt.state.model.thread("root").unwrap().clone();
    t.id = "new".into();
    t.tree_id = "new".into();
    t.cwd = "/home/me/b".into();
    t.state = burrow_protocol::ThreadState::Running;
    reply(&mut rt, ServerEvent::ThreadUpdated { thread: t });
    assert!(
        rt.find("opening-prompt").is_some(),
        "still waiting for the Ack"
    );
    reply(
        &mut rt,
        ServerEvent::Ack {
            req: Some(r),
            thread: Some("new".into()),
        },
    );
    assert_eq!(rt.state.focused(), Some("new"));
    assert!(rt.state.opening.is_none());
    // Its transcript isn't in yet: the prompt shows, not "Loading…".
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref() == Some("Fix the parser")),
        "the prompt shows in the new thread"
    );
    assert!(
        !rt.elements()
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.contains("Loading"))),
    );
    assert!(sent(&rt).contains(&ClientMsg::OpenThread {
        thread: "new".into()
    }));
}

#[test]
fn a_refused_new_session_gives_the_prompt_back() {
    let mut rt = runtime();
    rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
    click(&mut rt, "ultracode");
    rt.update(|s, _| s.composer = rune::TextEdit::new("Fix the parser"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    let r = last_req(&rt);
    reply(
        &mut rt,
        ServerEvent::Error {
            req: Some(r),
            code: burrow_protocol::ErrorCode::BadRequest,
            message: "/home/me/b is not a directory".into(),
            thread: None,
        },
    );
    assert!(rt.state.opening.is_none());
    assert_eq!(rt.state.new_root.as_deref(), Some("/home/me/b"));
    assert!(rt.state.new_ultracode, "with the options picked");
    assert_eq!(rt.state.composer.text, "Fix the parser");
    assert!(rt.find("new-root-cancel").is_some());
}

#[test]
fn leaving_a_new_session_before_its_ack_stays_put() {
    let mut rt = runtime();
    rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
    rt.update(|s, _| s.composer = rune::TextEdit::new("Fix the parser"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    let r = last_req(&rt);
    rt.update(|s, tx| s.open("c-done", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.state.opening.is_none());
    reply(
        &mut rt,
        ServerEvent::Ack {
            req: Some(r),
            thread: Some("new".into()),
        },
    );
    assert_eq!(rt.state.focused(), Some("c-done"), "no jump");
}

#[test]
fn a_branch_opens_at_once_without_return_to_parent() {
    let mut rt = runtime();
    set_setting(&mut rt, "return_to_parent", "false");
    rt.update(|s, tx| s.start_checkpoint(tx));
    rt.update(|s, _| s.composer = rune::TextEdit::new("And then?"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    assert!(rt.find("opening-prompt").is_some());
    let r = last_req(&rt);
    reply(
        &mut rt,
        ServerEvent::Error {
            req: Some(r),
            code: burrow_protocol::ErrorCode::Busy,
            message: "busy".into(),
            thread: None,
        },
    );
    assert!(
        matches!(
            rt.state.branch,
            Some(burrow_ui::PendingBranch::Checkpoint { .. })
        ),
        "the branch composer comes back"
    );
    assert_eq!(rt.state.composer.text, "And then?");

    // With the setting on (the default) the parent stays on screen.
    set_setting(&mut rt, "return_to_parent", "true");
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    assert!(rt.state.opening.is_none());
    assert_eq!(rt.state.focused(), Some("root"));
}

/// Changes thread `id` as the daemon would (a `ThreadUpdated`).
fn change(rt: &mut Runtime<State>, id: &str, f: impl FnOnce(&mut burrow_protocol::Thread)) {
    let mut t = rt.state.model.thread(id).unwrap().clone();
    f(&mut t);
    reply(rt, ServerEvent::ThreadUpdated { thread: t });
}

#[test]
fn mark_for_parent_toggles_and_shows_in_the_parents_composer() {
    let mut rt = runtime();
    rt.update(|s, tx| s.open("c-done", tx));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "mark");
    assert!(sent(&rt).contains(&ClientMsg::SetMarked {
        thread: "c-done".into(),
        on: true
    }));
    assert_eq!(rt.state.focused(), Some("c-done"), "marking stays");
    change(&mut rt, "c-done", |t| {
        t.marked = true;
        t.concluding = Some(burrow_protocol::Concluding::Writing);
    });
    rt.update(|s, tx| s.open("root", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("marked-c-done").is_some());
    assert!(rt.find("marked-conclude-c-done").is_none(), "being written");
    // A message now waits for it: the queue says so, and Send now sends it.
    change(&mut rt, "root", |t| {
        t.queued = vec![burrow_protocol::QueuedMessage {
            id: "q1".into(),
            text: "What now?".into(),
            attachments: Vec::new(),
            refine: false,
            skip_wait: false,
        }]
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("queued-q1").is_some());
    click(&mut rt, "queued-now-q1");
    assert!(sent(&rt).contains(&ClientMsg::SendQueuedNow {
        thread: "root".into(),
        id: "q1".into()
    }));
    // Failed: Retry concludes again; × unmarks.
    change(&mut rt, "c-done", |t| {
        t.concluding = Some(burrow_protocol::Concluding::Failed {
            error: "quota".into(),
        })
    });
    rt.frame(1.0 / 60.0);
    click(&mut rt, "marked-conclude-c-done");
    assert!(sent(&rt).contains(&ClientMsg::Conclude {
        thread: "c-done".into()
    }));
    click(&mut rt, "marked-unmark-c-done");
    assert!(sent(&rt).contains(&ClientMsg::SetMarked {
        thread: "c-done".into(),
        on: false
    }));
}

#[test]
fn a_concluded_branch_refines_its_conclusion_until_told_not_to() {
    let mut rt = runtime();
    change(&mut rt, "c-done", |t| {
        t.conclusion = Some(burrow_protocol::Conclusion {
            message_uuid: "x".into(),
            text: "Fine.".into(),
            at: 0,
            stale: false,
        })
    });
    rt.update(|s, tx| s.open("c-done", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("refining").is_some());
    rt.update(|s, _| s.composer = rune::TextEdit::new("Shorter."));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    let last_send = |rt: &Runtime<State>| {
        sent(rt).iter().rev().find_map(|m| match m {
            ClientMsg::SendMessage { refine, .. } => Some(*refine),
            _ => None,
        })
    };
    assert_eq!(last_send(&rt), Some(true));
    rt.update(|s, tx| s.open("c-done", tx));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "refining-off");
    assert!(rt.find("refining").is_none());
    rt.update(|s, _| s.composer = rune::TextEdit::new("Something else."));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    assert_eq!(last_send(&rt), Some(false));
}

#[test]
fn editing_a_later_prompt_branches_and_the_branch_can_take_its_place() {
    let mut rt = runtime();
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::MAIN_BRANCH.into());
        let mut msgs = demo::messages();
        let mut later = msgs[0].clone();
        later.uuid = "m-later".into();
        later.markdown = "And the tests?".into();
        later.turn = 1;
        msgs.push(later);
        s.model
            .apply_event(&burrow_protocol::ServerEvent::Transcript {
                thread: "root".into(),
                messages: msgs,
            });
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    let (x, y) = rt.find("md-m-later").unwrap();
    rt.pointer_move(x, y);
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "edit-m-later");
    assert!(rt.find("editor").is_some(), "inline editor open");
    rt.update(|s, _| s.edit_text = rune::TextEdit::new("And the benchmarks?"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "edit-send");
    assert!(
        matches!(
            sent(&rt).last(),
            Some(ClientMsg::Checkpoint { parent, at: Some(_), text, .. })
                if parent == "root" && text == "And the benchmarks?"
        ),
        "a new branch, the original staying: {:?}",
        sent(&rt).last()
    );
    assert!(rt.state.editing.is_none());
    // A branch from the end of the first turn made main.
    rt.update(|s, tx| s.open("c-cp-done", tx));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "make-main");
    assert!(sent(&rt).contains(&ClientMsg::SetMain {
        thread: "c-cp-done".into(),
        on: true
    }));
    change(&mut rt, "root", |t| {
        t.main_branch = Some("c-cp-done".into())
    });
    // Opening the session now shows it, the root's first turn above it.
    rt.update(|s, tx| s.open("root", tx));
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(rt.state.nav.focus.as_deref(), Some("c-cp-done"));
    assert!(rt.find("md-m-reply").is_some(), "the turn it goes on from");
    assert!(
        rt.find("md-m-later").is_none(),
        "not the original's next turn"
    );
    assert!(rt.find("pinned-quote").is_none());
    // The original line is a chip at the fork.
    click(&mut rt, "original-root");
    assert_eq!(rt.state.nav.focus.as_deref(), Some("root"));
    assert!(rt.find("md-m-later").is_some());
    // Its banner, at the top: this line main again.
    rt.wheel(600.0, 200.0, 5000.0);
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "original-main");
    assert!(sent(&rt).contains(&ClientMsg::SetMain {
        thread: "c-cp-done".into(),
        on: false
    }));
}

#[test]
fn links_open_in_the_browser() {
    let mut rt = runtime();
    rt.update(|s, _| {
        let mut msgs = demo::messages();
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

/// Drawn opacity of the element keyed `key`, ancestors included.
fn opacity(rt: &Runtime<State>, key: &str) -> f32 {
    rt.presented(key)
        .unwrap_or_else(|| panic!("no element {key:?}"))
        .1
}

#[test]
fn plus_on_a_topic_starts_a_session_in_it() {
    let mut rt = topic_runtime((1280.0, 1400.0));
    set_setting(&mut rt, "default_folder", "/home/me/Projects");
    let key = "new-in-voice";
    // Hidden until the row is hovered, so the list stays calm.
    assert!(opacity(&rt, key) < 0.01);
    let (x, y) = rt.find("topic-voice").unwrap();
    rt.pointer_move(x, y);
    settle(&mut rt);
    assert!(opacity(&rt, key) > 0.99, "shown on hover");
    click(&mut rt, key);
    assert_eq!(rt.state.new_root.as_deref(), Some("/home/me/Projects"));
    assert!(rt.state.overlay.is_none(), "no folder picker");
    // The press is the button's alone: the topic stays open.
    assert!(rt.find("tree-v1").is_some());
    // Another folder keeps the topic and what was typed.
    rt.update(|s, _| s.composer = rune::TextEdit::new("Which microphone?"));
    click(&mut rt, "new-folder");
    assert!(rt.find("path-input").is_some());
    rt.update(|s, tx| s.pick_folder("/home/me/bot".into(), tx));
    rt.update(|s, tx| s.submit(tx));
    match sent(&rt).last() {
        Some(ClientMsg::NewSession {
            cwd, text, topic, ..
        }) => {
            assert_eq!(
                (cwd.as_str(), text.as_str(), topic.as_deref()),
                ("/home/me/bot", "Which microphone?", Some("voice"))
            );
        }
        other => panic!("{other:?}"),
    }
    // Loose sessions have no topic to start in.
    assert!(rt.find("topic-loose").is_some() && rt.find("new-in-loose").is_none());
}

#[test]
fn plus_in_the_phone_drawer_closes_it() {
    let mut rt = topic_runtime((380.0, 1400.0));
    set_setting(&mut rt, "default_folder", "/home/me/Projects");
    click(&mut rt, "menu");
    settle(&mut rt);
    let key = "new-in-voice";
    assert!(opacity(&rt, key) > 0.99, "no hover on touch");
    click(&mut rt, key);
    assert_eq!(rt.state.new_topic.as_deref(), Some("voice"));
    assert!(!rt.state.drawer);
    assert!(rt.find("left-bar").is_none());
}

/// Scrolls the modal's page down until `key` is on screen in it.
fn scroll_to(rt: &mut Runtime<State>, key: &str) {
    let modal = rt.presented("modal").unwrap().0;
    for _ in 0..40 {
        let r = rt.presented(key).map(|(r, _)| r);
        if r.is_some_and(|r| r[1] >= modal[1] && r[1] + r[3] <= modal[1] + modal[3]) {
            break;
        }
        rt.wheel(modal[0] + 100.0, modal[1] + 300.0, -150.0);
        for _ in 0..20 {
            rt.frame(1.0 / 60.0);
        }
    }
}

#[test]
fn settings_offer_exact_models_and_efforts() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    click(&mut rt, "settings");
    let modal = rt.presented("modal").unwrap().0;
    // Every version fits in the modal, one row per family.
    for key in [
        "set-default_model-claude-opus-4-6",
        "set-default_model-claude-fable-5",
        "set-default_effort-max",
    ] {
        let (r, _) = rt.presented(key).unwrap_or_else(|| panic!("no {key}"));
        assert!(r[0] + r[2] <= modal[0] + modal[2], "{key} inside the modal");
    }
    let opus = rt.presented("set-default_model-claude-opus-5-5").unwrap().0;
    let opus_old = rt.presented("set-default_model-claude-opus-4-6").unwrap().0;
    assert_eq!(opus[1], opus_old[1], "a family's versions share a row");
    scroll_to(&mut rt, "set-default_model-claude-opus-5-5");
    click(&mut rt, "set-default_model-claude-opus-5-5");
    // The page scrolls inside the modal.
    rt.wheel(modal[0] + 100.0, modal[1] + 300.0, -5000.0);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    let effort = rt.presented("set-default_effort-high").unwrap().0;
    assert!(
        effort[1] + effort[3] <= modal[1] + modal[3],
        "scrolled into view"
    );
    click(&mut rt, "set-default_effort-high");
    let msgs = sent(&rt);
    assert!(msgs.contains(&ClientMsg::SetSetting {
        key: "default_model".into(),
        value: "claude-opus-5-5".into()
    }));
    assert!(msgs.contains(&ClientMsg::SetSetting {
        key: "default_effort".into(),
        value: "high".into()
    }));
    assert_eq!(rt.state.model.setting("default_model"), "claude-opus-5-5");
    // Back to Claude Code's default.
    click(&mut rt, "set-default_model-default");
    click(&mut rt, "set-default_effort-default");
    let msgs = sent(&rt);
    assert_eq!(
        &msgs[msgs.len() - 2..],
        &[
            ClientMsg::SetSetting {
                key: "default_model".into(),
                value: String::new()
            },
            ClientMsg::SetSetting {
                key: "default_effort".into(),
                value: String::new()
            }
        ]
    );
}

#[test]
fn dropped_files_become_attachments() {
    let mut rt = runtime();
    let files = vec![
        std::path::PathBuf::from("/tmp/notes.md"),
        std::path::PathBuf::from("relative/plan.txt"),
    ];
    // Over the conversation, not only the composer.
    let (x, y) = rt.find("md-m-reply").unwrap();
    rt.drag_files(files.clone(), Some((x, y)));
    rt.frame(1.0 / 60.0);
    assert!(rt.state.drop_hover, "drop highlight while hovering");
    rt.drop_files(files.clone(), Some((x, y)));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.drop_hover);
    let cwd = std::env::current_dir().unwrap();
    let relative = cwd.join("relative/plan.txt").display().to_string();
    assert_eq!(rt.state.attachments, ["/tmp/notes.md", relative.as_str()]);
    // Dropping the same file again doesn't attach it twice.
    let (x, y) = rt.find("composer-input").unwrap();
    rt.drag_files(files[..1].to_vec(), Some((x, y)));
    rt.drop_files(files[..1].to_vec(), Some((x, y)));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.attachments.len(), 2);
    assert!(rt.find("attachment-1").is_some(), "shown as chips");
    click(&mut rt, "send");
    match sent(&rt).last() {
        Some(ClientMsg::SendMessage {
            thread,
            text,
            attachments,
            ..
        }) => {
            assert_eq!(thread, "root");
            // The daemon lists them (and sends images as images).
            assert_eq!(text, "");
            assert_eq!(*attachments, ["/tmp/notes.md", relative.as_str()]);
        }
        other => panic!("expected a message, got {other:?}"),
    }
    assert!(rt.state.attachments.is_empty());
}

#[test]
fn ultracode_toggles_the_thread() {
    let mut rt = runtime();
    click(&mut rt, "ultracode");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetUltracode {
            thread: "root".into(),
            on: true
        })
    );
    // The daemon echoes the thread with ultracode on; the pill turns it off.
    rt.update(|s, _| edit_thread(s, "root", |t| t.ultracode = true));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "ultracode");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetUltracode {
            thread: "root".into(),
            on: false
        })
    );
}

#[test]
fn ultracode_for_a_new_session() {
    let mut rt = runtime();
    rt.update(|s, tx| s.begin_new_root("/home/me/other".into(), tx));
    rt.frame(1.0 / 60.0);
    let before = sent(&rt).len();
    click(&mut rt, "ultracode");
    assert!(rt.state.new_ultracode);
    assert_eq!(
        sent(&rt).len(),
        before,
        "nothing sent until the first prompt"
    );
    rt.update(|s, _| s.composer = rune::TextEdit::new("Plan the migration"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    match sent(&rt).last() {
        Some(ClientMsg::NewSession {
            cwd,
            text,
            ultracode,
            ..
        }) => {
            assert_eq!(cwd, "/home/me/other");
            assert_eq!(text, "Plan the migration");
            assert!(ultracode);
        }
        other => panic!("expected a new session, got {other:?}"),
    }
    assert!(!rt.state.new_ultracode, "reset for the next session");
}

#[test]
fn composer_controls_fit_on_a_phone() {
    let mut rt = runtime_sized((380.0, 800.0));
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            t.state = burrow_protocol::ThreadState::Running
        });
        s.attachments
            .push("/tmp/a-rather-long-file-name.txt".into());
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    let card = rt.presented("composer-card").unwrap().0;
    let right = card[0] + card[2];
    for key in [
        "attach",
        "model",
        "ultracode",
        "checkpoint",
        "interrupt",
        "send",
    ] {
        let (r, _) = rt.presented(key).unwrap_or_else(|| panic!("no {key}"));
        assert!(
            r[0] >= card[0] && r[0] + r[2] <= right + 0.5,
            "{key} {r:?} inside the composer {card:?}"
        );
    }
}

/// Whether the choice keyed `key` is drawn as the chosen one (accent fill).
fn chosen(rt: &Runtime<State>, key: &str) -> bool {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no element {key:?}"))
        .fill
        .a
        > 0.0
}

fn set_setting(rt: &mut Runtime<State>, key: &str, value: &str) {
    rt.update(|s, _| {
        s.model.settings.retain(|(k, _)| k != key);
        s.model.settings.push((key.into(), value.into()));
    });
    rt.frame(1.0 / 60.0);
}

#[test]
fn a_family_alias_shows_as_latest() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    // What the old Settings page stored.
    set_setting(&mut rt, "default_model", "opus");
    click(&mut rt, "settings");
    assert!(chosen(&rt, "set-default_model-opus"));
    assert!(!chosen(&rt, "set-default_model-default"));
    assert!(!chosen(&rt, "set-default_model-claude-opus-5-5"));
    let modal = rt.presented("modal").unwrap().0;
    rt.wheel(modal[0] + 100.0, modal[1] + 300.0, -5000.0);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "set-default_model-sonnet");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetSetting {
            key: "default_model".into(),
            value: "sonnet".into()
        })
    );
}

#[test]
fn settings_fit_a_short_window() {
    let (w, h) = (360.0, 560.0);
    let mut rt = runtime_sized((w, h));
    rt.update(|s, _| s.show_overlay(burrow_ui::Overlay::Settings));
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    let modal = rt.presented("modal").unwrap().0;
    assert!(
        modal[1] >= 0.0 && modal[1] + modal[3] <= h,
        "{modal:?} within the window"
    );
    assert!(modal[0] >= 0.0 && modal[0] + modal[2] <= w);
    let close = rt.presented("modal-close").unwrap().0;
    assert!(close[1] >= 0.0, "Close on screen: {close:?}");
    let page = rt.presented("settings-scroll").unwrap().0;
    assert!(
        page[1] + page[3] <= modal[1] + modal[3],
        "the page scrolls inside"
    );
    click(&mut rt, "modal-close");
    assert!(rt.state.overlay.is_none());
}

/// Settings has a wider card than the other pages, its settings grouped
/// under headings, each name in a fixed column with its choices beside it.
#[test]
fn settings_group_beside_a_name_column() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    let settle = |rt: &mut Runtime<State>| {
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
    };
    rt.update(|s, _| s.show_overlay(burrow_ui::Overlay::NewSession));
    settle(&mut rt);
    let narrow_card = rt.presented("modal").unwrap().0;
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::COPILOT.into());
        s.show_overlay(burrow_ui::Overlay::Settings);
    });
    settle(&mut rt);
    let card = rt.presented("modal").unwrap().0;
    assert!(
        card[2] > narrow_card[2] + 150.0,
        "{card:?} wider than {narrow_card:?}"
    );
    for section in ["appearance", "conversations", "new-sessions", "system"] {
        assert!(
            rt.find(&format!("settings-section-{section}")).is_some(),
            "a {section} heading"
        );
    }
    // The choices of every setting start in one column, right of the names,
    // and the permission modes stay on one line beside a one-line name.
    let theme = rt.presented("set-theme-dark").unwrap().0;
    let name = text_rect(&rt, "Theme");
    assert!(theme[0] > name[0] + 200.0, "choices beside the name");
    scroll_to(&mut rt, "set-default_effort-default");
    let mode = rt
        .presented("set-default_permission_mode-inherit")
        .unwrap()
        .0;
    let plan = rt.presented("set-default_permission_mode-plan").unwrap().0;
    assert_eq!(mode[1], plan[1], "the modes share a row");
    let label = text_rect(&rt, "Claude Code permissions");
    assert!(label[3] < 24.0, "the name keeps one line: {label:?}");
    // No empty caption before Claude Code's default or the efforts.
    for key in [
        "set-default_model-default",
        "set-default_effort-default",
        "set-copilot_agent_mode-agent",
    ] {
        let r = rt.presented(key).unwrap().0;
        assert_eq!(r[0], theme[0], "{key} lines up with the others");
    }
    // On a phone the choices go under the name.
    let mut rt = runtime_sized((390.0, 844.0));
    rt.update(|s, _| s.show_overlay(burrow_ui::Overlay::Settings));
    settle(&mut rt);
    let theme = rt.presented("set-theme-dark").unwrap().0;
    let name = text_rect(&rt, "Theme");
    assert!(theme[1] > name[1] + name[3] - 1.0, "choices under the name");
}

#[test]
fn plus_shows_at_rest_without_hover() {
    // A tablet: wide, but touch.
    let mut rt = topic_runtime((1280.0, 1400.0));
    rt.set_touch_controls(true);
    settle(&mut rt);
    assert!(opacity(&rt, "new-in-voice") > 0.99);
}

#[test]
fn a_cancelled_new_session_leaves_no_options_behind() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    rt.update(|s, tx| s.begin_new_root("/home/me/a".into(), tx));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "ultracode");
    click(&mut rt, "model");
    click(&mut rt, "model-claude-haiku-4-5");
    click(&mut rt, "effort-max");
    click(&mut rt, "new-root-cancel");
    rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
    rt.update(|s, _| s.composer = rune::TextEdit::new("hi"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    match sent(&rt).last() {
        Some(ClientMsg::NewSession {
            cwd,
            model,
            effort,
            ultracode,
            ..
        }) => {
            assert_eq!(cwd, "/home/me/b");
            assert_eq!((model, effort), (&None, &None), "the Settings defaults");
            assert!(!ultracode);
        }
        other => panic!("expected a new session, got {other:?}"),
    }
}

#[test]
fn a_new_session_can_pick_claude_codes_default_over_the_settings() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    set_setting(&mut rt, "default_model", "claude-opus-5-5");
    rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "model");
    click(&mut rt, "model-default");
    assert!(chosen(&rt, "model-default"));
    rt.update(|s, _| s.composer = rune::TextEdit::new("hi"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    match sent(&rt).last() {
        Some(ClientMsg::NewSession { model, .. }) => {
            assert_eq!(model.as_deref(), Some(""), "no --model, as shown")
        }
        other => panic!("expected a new session, got {other:?}"),
    }
}

/// The agent pill opens a list; pick `backend` from it.
fn pick_agent(rt: &mut Runtime<State>, backend: &str) {
    click(rt, "backend");
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("agent-menu").is_some(), "the pill opens a list");
    click(rt, &format!("agent-{backend}"));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("agent-menu").is_none(), "picking closes the list");
}

#[test]
fn the_agent_and_model_pickers_show_quota_use() {
    use burrow_protocol::{AgentUsage, UsageLimit};
    let mut rt = runtime_sized((1280.0, 1000.0));
    rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::CODEX.into());
        s.model.apply_event(&ServerEvent::AgentUsage {
            usage: vec![AgentUsage {
                backend: "codex".into(),
                checked_at: 1,
                limits: vec![
                    UsageLimit {
                        group: String::new(),
                        window: "5h".into(),
                        used: 30.0,
                        resets_at: None,
                    },
                    UsageLimit {
                        group: String::new(),
                        window: "week".into(),
                        used: 92.4,
                        resets_at: None,
                    },
                ],
                error: None,
            }],
        });
    });
    // The pill fades in and the row makes room: let it settle.
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "backend");
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("agent-menu").is_some(), "the pill opens a list");
    let codex = rt.find("agent-codex").expect("Codex is offered");
    let line = text_rect(&rt, "5h 30% · week 92%");
    assert!(
        (line[1] + line[3] / 2.0 - codex.1).abs() < 20.0,
        "in Codex's row"
    );
    click(&mut rt, "agent-codex");
    rt.frame(1.0 / 60.0);
    click(&mut rt, "model");
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("model-menu").is_some());
    text_rect(&rt, "5h 30% · week 92%");
}

#[test]
fn the_composer_shows_how_full_the_context_is() {
    use burrow_protocol::ContextUsage;
    let mut rt = runtime_sized((1280.0, 1000.0));
    assert_eq!(rt.state.focused(), Some("root"));
    assert!(rt.find("context-meter").is_none(), "hidden while unknown");
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            t.context = Some(ContextUsage {
                used: 84_000,
                window: Some(200_000),
            })
        })
    });
    rt.frame(1.0 / 60.0);
    let meter = rt.find("context-meter").expect("the ring shows");
    let model = rt.find("model").unwrap();
    assert!(
        (meter.1 - model.1).abs() < 4.0 && meter.0 > model.0,
        "beside the model picker"
    );
    let label = |rt: &Runtime<State>| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("context-meter"))
            .and_then(|e| e.label)
    };
    assert_eq!(label(&rt).as_deref(), Some("Context: 84k of 200k tokens"));
    // Resting the pointer on it says the same.
    rt.pointer_move(meter.0, meter.1);
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(
        rt.help_tooltip().map(|(h, _)| h.to_string()).as_deref(),
        Some("84k of 200k tokens")
    );
    // No window known: the count alone.
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            t.context = Some(ContextUsage {
                used: 15_389,
                window: None,
            })
        })
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(label(&rt).as_deref(), Some("Context: 15k tokens"));
    // Another thread's composer shows its own (none).
    open(&mut rt, "c-read");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("context-meter").is_none());
}

#[test]
fn a_new_session_can_run_on_copilot() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
    rt.frame(1.0 / 60.0);
    assert!(
        rt.find("backend").is_none(),
        "no choice when the daemon has no Copilot"
    );
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::COPILOT.into())
    });
    set_setting(&mut rt, "copilot_default_model", "gpt-6.1-terra");
    // The pill fades in and the row makes room: let it settle.
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("ultracode").is_some(), "Claude Code by default");
    pick_agent(&mut rt, "copilot");
    assert_eq!(rt.state.new_backend.as_deref(), Some("copilot"));
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("ultracode").is_none(), "ultracode is Claude Code's");
    click(&mut rt, "model");
    assert!(
        chosen(&rt, "model-gpt-6.1-terra"),
        "Copilot's default model from Settings"
    );
    assert!(
        rt.find("model-claude-opus-5-5").is_none(),
        "no Claude Code ids"
    );
    click(&mut rt, "model-claude-haiku-5.5");
    // Copilot's agent mode and permissions, from Settings until picked.
    assert!(chosen(&rt, "permission-agent-agent"));
    assert!(chosen(&rt, "permission-inherit"));
    click(&mut rt, "permission-agent-autopilot");
    click(&mut rt, "permission-assisted");
    assert!(chosen(&rt, "permission-agent-autopilot"));
    rt.update(|s, _| s.composer = rune::TextEdit::new("hi"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    match sent(&rt).last() {
        Some(ClientMsg::NewSession {
            backend,
            model,
            ultracode,
            permission_mode,
            ..
        }) => {
            assert_eq!(backend.as_deref(), Some("copilot"));
            assert_eq!(model.as_deref(), Some("claude-haiku-5.5"));
            assert_eq!(permission_mode.as_deref(), Some("autopilot+assisted"));
            assert!(!ultracode);
        }
        other => panic!("expected a new session, got {other:?}"),
    }
}

#[test]
fn a_new_session_can_run_on_codex() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
    rt.update(|s, _| {
        for f in [
            burrow_protocol::features::COPILOT,
            burrow_protocol::features::CODEX,
        ] {
            s.model.features.push(f.into());
        }
    });
    set_setting(&mut rt, "codex_default_model", "gpt-6.1-sol");
    let settle = |rt: &mut Runtime<State>| {
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
    };
    settle(&mut rt);
    // The pill opens a list of every agent the daemon offers.
    pick_agent(&mut rt, "copilot");
    assert_eq!(rt.state.new_backend.as_deref(), Some("copilot"));
    settle(&mut rt);
    pick_agent(&mut rt, "codex");
    assert_eq!(rt.state.new_backend.as_deref(), Some("codex"));
    settle(&mut rt);
    text_rect(&rt, "What should Codex work on?");
    assert!(rt.find("ultracode").is_none(), "ultracode is Claude Code's");
    click(&mut rt, "model");
    assert!(
        chosen(&rt, "model-gpt-6.1-sol"),
        "Codex's default model from Settings"
    );
    assert!(rt.find("model-claude-opus-5-5").is_none(), "no Claude ids");
    assert!(
        rt.find("model-claude-haiku-5.5").is_none(),
        "no Copilot ids"
    );
    click(&mut rt, "model-gpt-6-luna");
    // Codex's efforts go one beyond Claude Code's.
    click(&mut rt, "effort-ultra");
    rt.update(|s, _| s.composer = rune::TextEdit::new("hi"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    match sent(&rt).last() {
        Some(ClientMsg::NewSession {
            backend,
            model,
            effort,
            ultracode,
            ..
        }) => {
            assert_eq!(backend.as_deref(), Some("codex"));
            assert_eq!(model.as_deref(), Some("gpt-6-luna"));
            assert_eq!(effort.as_deref(), Some("ultra"));
            assert!(!ultracode);
        }
        other => panic!("expected a new session, got {other:?}"),
    }
    // Back to Claude Code after the last agent; no Ultra there.
    rt.update(|s, tx| s.begin_new_root("/home/me/c".into(), tx));
    rt.update(|s, _| s.new_backend = Some("codex".into()));
    settle(&mut rt);
    pick_agent(&mut rt, "claude");
    assert_eq!(rt.state.new_backend.as_deref(), Some("claude"));
    settle(&mut rt);
    click(&mut rt, "model");
    assert!(rt.find("effort-max").is_some());
    assert!(rt.find("effort-ultra").is_none());
}

#[test]
fn settings_offer_codexs_rows() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    click(&mut rt, "settings");
    assert!(
        rt.find("set-codex_permission_mode-auto-review").is_none(),
        "no Codex rows without the Codex backend"
    );
    assert!(rt.find("set-default_backend-codex").is_none());
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::CODEX.into())
    });
    set_setting(&mut rt, "codex_permission_mode", "inherit");
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    // Codex alone: the agent choice offers it, without Copilot.
    assert!(rt.find("set-default_backend-codex").is_some());
    assert!(rt.find("set-default_backend-copilot").is_none());
    assert!(rt.find("set-copilot_permission_mode-inherit").is_none());
    text_rect(&rt, "Claude Code permissions");
    text_rect(&rt, "Show all Claude Code and Codex sessions");
    assert!(chosen(&rt, "set-codex_permission_mode-inherit"));
    for mode in ["read-only", "ask", "auto", "full-access"] {
        assert!(
            rt.find(&format!("set-codex_permission_mode-{mode}"))
                .is_some()
        );
    }
    scroll_to(&mut rt, "set-codex_permission_mode-auto-review");
    click(&mut rt, "set-codex_permission_mode-auto-review");
    assert!(sent(&rt).contains(&ClientMsg::SetSetting {
        key: "codex_permission_mode".into(),
        value: "auto-review".into(),
    }));
    scroll_to(&mut rt, "set-codex_default_model-gpt-6-luna");
    assert!(chosen(&rt, "set-codex_default_model-default"));
    click(&mut rt, "set-codex_default_model-gpt-6-luna");
    assert!(sent(&rt).contains(&ClientMsg::SetSetting {
        key: "codex_default_model".into(),
        value: "gpt-6-luna".into(),
    }));
}

#[test]
fn settings_offer_navigator_agent_and_model() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    click(&mut rt, "settings");
    assert!(
        rt.find("settings-section-navigator").is_none(),
        "no Navigator section without the feature"
    );
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::NAVIGATOR.into());
        s.model
            .features
            .push(burrow_protocol::features::CODEX.into());
    });
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("settings-section-navigator").is_some());
    assert!(chosen(&rt, "set-navigator_backend-claude"));
    assert!(chosen(&rt, "set-navigator_model-opus"));

    scroll_to(&mut rt, "set-navigator_model-sonnet");
    click(&mut rt, "set-navigator_model-sonnet");
    assert!(sent(&rt).contains(&ClientMsg::SetSetting {
        key: "navigator_model".into(),
        value: "sonnet".into(),
    }));

    // Switching the navigator agent clears the saved Claude model and shows
    // the new agent's models.
    scroll_to(&mut rt, "set-navigator_backend-codex");
    click(&mut rt, "set-navigator_backend-codex");
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert!(sent(&rt).contains(&ClientMsg::SetSetting {
        key: "navigator_backend".into(),
        value: "codex".into(),
    }));
    assert!(chosen(&rt, "set-navigator_backend-codex"));
    assert!(chosen(&rt, "set-navigator_model-default"));
    assert!(rt.find("set-navigator_model-gpt-6-luna").is_some());

    // With profiles on, the work side only offers cleared agents.
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::PROFILES.into());
        s.model
            .features
            .push(burrow_protocol::features::cleared("codex"));
    });
    for _ in 0..20 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("set-navigator_work_backend-claude").is_none());
    assert!(rt.find("set-navigator_work_model-gpt-6-luna").is_some());
}

#[test]
fn settings_offer_each_agents_permission_modes() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    click(&mut rt, "settings");
    assert!(rt.find("set-default_permission_mode-auto").is_some());
    assert!(
        rt.find("set-copilot_permission_mode-allow-all").is_none(),
        "no Copilot rows without the Copilot backend"
    );
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::COPILOT.into())
    });
    set_setting(&mut rt, "copilot_permission_mode", "inherit");
    set_setting(&mut rt, "copilot_agent_mode", "agent");
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    // Claude's modes and Copilot's, each on its own row; Copilot's agent
    // mode on a row apart from its permissions.
    assert!(rt.find("set-default_permission_mode-acceptEdits").is_some());
    assert!(rt.find("set-default_permission_mode-autopilot").is_none());
    assert!(chosen(&rt, "set-copilot_permission_mode-inherit"));
    assert!(rt.find("set-copilot_permission_mode-assisted").is_some());
    assert!(rt.find("set-copilot_permission_mode-autopilot").is_none());
    assert!(chosen(&rt, "set-copilot_agent_mode-agent"));
    // Scroll the page inside the modal until a row is in view.
    scroll_to(&mut rt, "set-copilot_agent_mode-autopilot");
    click(&mut rt, "set-copilot_agent_mode-autopilot");
    assert!(sent(&rt).contains(&ClientMsg::SetSetting {
        key: "copilot_agent_mode".into(),
        value: "autopilot".into(),
    }));
    scroll_to(&mut rt, "set-copilot_permission_mode-assisted");
    click(&mut rt, "set-copilot_permission_mode-assisted");
    assert!(sent(&rt).contains(&ClientMsg::SetSetting {
        key: "copilot_permission_mode".into(),
        value: "assisted".into(),
    }));
}

#[test]
fn a_pending_branch_shows_its_parents_options() {
    let mut rt = runtime();
    // Split layout: the child is focused, the root shown beside it.
    click(&mut rt, "hl-c-read");
    assert_eq!(rt.state.focused(), Some("c-read"));
    rt.update(|s, _| {
        edit_thread(s, "root", |t| t.ultracode = true);
        s.branch = Some(burrow_ui::PendingBranch::Checkpoint {
            parent: "root".into(),
            at: None,
        });
    });
    rt.frame(1.0 / 60.0);
    // The pill shows what the branch inherits, and changes the root.
    click(&mut rt, "ultracode");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetUltracode {
            thread: "root".into(),
            on: false
        })
    );
}

// ---------------------------------------------------------------- dictation

use burrow_ui::dictation::{Dictation, Recorder};

/// A 16 kHz mono WAV of `samples` silent samples.
fn wav(samples: u32) -> Vec<u8> {
    let data = samples * 2;
    let mut v = b"RIFF".to_vec();
    v.extend((36 + data).to_le_bytes());
    v.extend(b"WAVEfmt ");
    v.extend(16u32.to_le_bytes());
    v.extend(1u16.to_le_bytes()); // PCM
    v.extend(1u16.to_le_bytes()); // mono
    v.extend(16_000u32.to_le_bytes());
    v.extend(32_000u32.to_le_bytes());
    v.extend(2u16.to_le_bytes());
    v.extend(16u16.to_le_bytes());
    v.extend(b"data");
    v.extend(data.to_le_bytes());
    v.resize(44 + data as usize, 0);
    v
}

/// A stand-in for pw-record, as a `BURROW_RECORDER` template: writes a
/// short WAV into `{file}`, then records until interrupted. Returns the
/// recorder and the WAV it writes.
fn fake_recorder(name: &str) -> (Recorder, Vec<u8>) {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("recorder-{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    let audio = wav(1600);
    std::fs::write(dir.join("fixture.wav"), &audio).unwrap();
    std::fs::write(
        dir.join("rec.sh"),
        "cp \"$(dirname \"$0\")/fixture.wav\" \"$1\"\nexec sleep 30\n",
    )
    .unwrap();
    let template = format!("sh {} {{file}}", dir.join("rec.sh").display());
    (Recorder::from_template(&template).unwrap(), audio)
}

/// The demo with a recorder installed (the daemon offers dictation).
fn dictation_runtime(name: &str) -> (Runtime<State>, Vec<u8>) {
    let mut rt = runtime();
    let (recorder, audio) = fake_recorder(name);
    rt.update(move |s, _| s.recorder = Some(recorder));
    rt.frame(1.0 / 60.0);
    (rt, audio)
}

/// The recording's file, once the recorder has written `len` bytes to it.
fn recorded(rt: &Runtime<State>, len: usize) -> std::path::PathBuf {
    let Dictation::Recording { path, .. } = &rt.state.dictation else {
        panic!("not recording: {:?}", rt.state.dictation);
    };
    for _ in 0..300 {
        if std::fs::metadata(path).is_ok_and(|m| m.len() == len as u64) {
            return path.clone();
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the recorder wrote nothing to {path:?}");
}

/// Records with the fake recorder and stops: returns the Transcribe's req.
fn dictate(rt: &mut Runtime<State>, audio: &[u8]) -> u64 {
    click(rt, "dictate");
    assert!(rt.find("dictation-timer").is_some(), "elapsed time shown");
    let path = recorded(rt, audio.len());
    click(rt, "dictate");
    assert!(!path.exists(), "the recording's file is deleted");
    match &rt.state.dictation {
        Dictation::Transcribing { req, .. } => *req,
        other => panic!("expected to be transcribing, got {other:?}"),
    }
}

/// Feeds a daemon message the way the connection does; returns whether the
/// UI asked to redraw for it.
fn server(rt: &mut Runtime<State>, event: burrow_protocol::ServerEvent) -> bool {
    let msg = burrow_protocol::ServerMsg { seq: 99, event };
    let redraw = std::rc::Rc::new(std::cell::Cell::new(false));
    let r = redraw.clone();
    rt.update_if(move |s, tx| {
        r.set(s.apply(&msg, tx));
        r.get()
    });
    rt.frame(1.0 / 60.0);
    redraw.get()
}

#[test]
fn the_mic_needs_the_feature_and_a_recorder() {
    let mut rt = runtime();
    assert!(rt.find("dictate").is_none(), "no recorder: no mic");
    let (recorder, _) = fake_recorder("feature");
    rt.update(move |s, _| s.recorder = Some(recorder));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("dictate").is_some());
    rt.update(|s, _| s.model.features.clear());
    rt.frame(1.0 / 60.0);
    assert!(
        rt.find("dictate").is_none(),
        "the daemon doesn't transcribe"
    );
}

#[test]
fn stopping_a_recording_sends_it_to_transcribe() {
    use base64::Engine;
    let (mut rt, audio) = dictation_runtime("send");
    dictate(&mut rt, &audio);
    match sent(&rt).last() {
        Some(ClientMsg::Transcribe { audio: b64, mime }) => {
            assert_eq!(mime.as_deref(), Some("audio/wav"));
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap();
            assert_eq!(bytes, audio, "the recorder's WAV, as written");
        }
        other => panic!("expected a Transcribe, got {other:?}"),
    }
    assert!(rt.find("dictation-busy").is_some(), "Transcribing… shown");
    assert!(rt.find("dictation-timer").is_none());
}

#[test]
fn a_transcription_is_typed_at_the_caret() {
    let (mut rt, audio) = dictation_runtime("insert");
    rt.update(|s, _| {
        s.composer = rune::TextEdit::new("Rename it");
        s.composer.set_caret("Rename".len());
    });
    let req = dictate(&mut rt, &audio);
    // A stale answer (a cancelled request) changes nothing.
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req + 100),
            text: "stale words".into(),
        },
    );
    assert_eq!(rt.state.composer.text, "Rename it");
    assert!(matches!(rt.state.dictation, Dictation::Transcribing { .. }));
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req),
            text: " the parser module ".into(),
        },
    );
    assert_eq!(rt.state.composer.text, "Rename the parser module it");
    assert!(matches!(rt.state.dictation, Dictation::Idle));
    assert!(rt.find("dictation-busy").is_none());
    assert!(rt.find("dictate").is_some());
}

#[test]
fn send_while_dictating_sends_once_the_words_are_in() {
    let (mut rt, audio) = dictation_runtime("then-send");
    assert!(rt.state.focused().is_some(), "the demo focuses a thread");
    rt.update(|s, _| s.composer = rune::TextEdit::new(""));
    // Send is live while recording, with an empty composer.
    click(&mut rt, "dictate");
    recorded(&rt, audio.len());
    click(&mut rt, "send");
    let req = match &rt.state.dictation {
        Dictation::Transcribing {
            req,
            send_to: Some(_),
            ..
        } => *req,
        other => panic!("expected to transcribe then send, got {other:?}"),
    };
    assert!(matches!(
        sent(&rt).last(),
        Some(ClientMsg::Transcribe { .. })
    ));
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req),
            text: "Run the tests".into(),
        },
    );
    assert!(matches!(rt.state.dictation, Dictation::Idle));
    match sent(&rt).last() {
        Some(ClientMsg::SendMessage { text, .. }) => assert_eq!(text, "Run the tests"),
        other => panic!("expected the message sent, got {other:?}"),
    }
    assert_eq!(rt.state.composer.text, "", "the composer is cleared");

    // Send pressed while transcribing (the mic stopped it) also sends.
    let req = dictate(&mut rt, &audio);
    click(&mut rt, "send");
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req),
            text: "And commit".into(),
        },
    );
    assert!(
        matches!(sent(&rt).last(), Some(ClientMsg::SendMessage { text, .. }) if text == "And commit")
    );
}

#[test]
fn a_plain_stop_only_types_the_words() {
    let (mut rt, audio) = dictation_runtime("no-send");
    let req = dictate(&mut rt, &audio);
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req),
            text: "just words".into(),
        },
    );
    assert!(rt.state.composer.text.contains("just words"));
    assert!(!matches!(
        sent(&rt).last(),
        Some(ClientMsg::SendMessage { .. })
    ));
}

/// Selects part of the demo reply, where Branch and Comment both show.
fn select_reply(rt: &mut Runtime<State>) {
    let r = text_rect(rt, "points");
    let y = r[1] + r[3] / 2.0;
    drag(rt, (r[0] + 1.0, y), (r[0] + 90.0, y));
    assert!(rt.state.selection.is_some());
}

#[test]
fn the_toolbar_has_voice_parts_only_with_dictation() {
    let mut rt = runtime();
    select_reply(&mut rt);
    assert!(rt.find("branch-btn").is_some());
    assert!(
        rt.find("branch-voice").is_none(),
        "no recorder: no mic part"
    );
    let (mut rt, _) = dictation_runtime("toolbar");
    select_reply(&mut rt);
    assert!(rt.find("branch-voice").is_some());
    assert!(rt.find("comment-voice").is_some());
}

#[test]
fn branch_by_voice_opens_the_branch_and_records_its_question() {
    let (mut rt, audio) = dictation_runtime("branch-voice");
    select_reply(&mut rt);
    let quote = rt.state.selection.as_ref().unwrap().quote.clone();
    click(&mut rt, "branch-voice");
    assert!(rt.state.branch.is_some(), "the branch is pending");
    recorded(&rt, audio.len());
    click(&mut rt, "send");
    let Dictation::Transcribing { req, .. } = rt.state.dictation else {
        panic!("not transcribing: {:?}", rt.state.dictation);
    };
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req),
            text: "Why is that?".into(),
        },
    );
    match sent(&rt).last() {
        Some(ClientMsg::Fork { quote: q, text, .. }) => {
            assert_eq!(q, &quote);
            assert_eq!(text, "Why is that?");
        }
        other => panic!("expected a Fork, got {other:?}"),
    }
}

#[test]
fn comment_by_voice_types_the_remark_in_the_popover() {
    let (mut rt, audio) = dictation_runtime("comment-voice");
    select_reply(&mut rt);
    click(&mut rt, "comment-voice");
    assert!(rt.find("comment-popover").is_some(), "the popover opens");
    let req = dictate_stop(&mut rt, &audio);
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req),
            text: "This is wrong.".into(),
        },
    );
    assert_eq!(
        rt.state.comment_edit.as_ref().map(|e| e.text.text.as_str()),
        Some("This is wrong.")
    );
    assert_eq!(rt.state.composer.text, "", "not in the composer");
    click(&mut rt, "comment-done");
    assert_eq!(rt.state.comments[0].remark, "This is wrong.");
    assert!(!matches!(
        sent(&rt).last(),
        Some(ClientMsg::Fork { .. } | ClientMsg::SendMessage { .. })
    ));
}

/// Done while still recording: the popover closes once the words are in.
#[test]
fn comment_done_while_dictating_waits_for_the_words() {
    let (mut rt, audio) = dictation_runtime("comment-done-voice");
    select_reply(&mut rt);
    click(&mut rt, "comment-voice");
    recorded(&rt, audio.len());
    click(&mut rt, "comment-done");
    let Dictation::Transcribing { req, .. } = rt.state.dictation else {
        panic!("not transcribing: {:?}", rt.state.dictation);
    };
    assert!(
        rt.find("comment-popover").is_some(),
        "open until the words are in"
    );
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req),
            text: "Check this.".into(),
        },
    );
    assert!(rt.find("comment-popover").is_none());
    assert_eq!(rt.state.comments[0].remark, "Check this.");
}

/// Stops a recording already started (the mic): returns the Transcribe's req.
fn dictate_stop(rt: &mut Runtime<State>, audio: &[u8]) -> u64 {
    recorded(rt, audio.len());
    click(rt, "dictate");
    match &rt.state.dictation {
        Dictation::Transcribing { req, .. } => *req,
        other => panic!("expected to be transcribing, got {other:?}"),
    }
}

#[test]
fn an_error_ends_the_transcription() {
    let (mut rt, audio) = dictation_runtime("error");
    let req = dictate(&mut rt, &audio);
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Error {
            req: Some(req),
            code: burrow_protocol::ErrorCode::Backend,
            message: "dictation is not set up on this daemon".into(),
            thread: None,
        },
    );
    assert!(matches!(rt.state.dictation, Dictation::Idle));
    assert!(rt.find("error-banner").is_some(), "the banner says why");
}

/// What the daemon sends first on every connection, and again when a
/// client fell behind.
fn snapshot(rt: &Runtime<State>) -> burrow_protocol::ServerEvent {
    burrow_protocol::ServerEvent::Snapshot {
        protocol: burrow_protocol::PROTOCOL_VERSION,
        threads: rt.state.model.threads().cloned().collect(),
        active: vec![],
        settings: rt.state.model.settings.clone(),
        features: rt.state.model.features.clone(),
        topics: Vec::new(),
        statuses: Vec::new(),
        agent_models: Vec::new(),
        usage: Vec::new(),
    }
}

#[test]
fn only_a_dropped_connection_that_carried_it_ends_a_transcription() {
    let (mut rt, audio) = dictation_runtime("reconnect");
    // A resync Snapshot on the same connection: the answer still comes.
    dictate(&mut rt, &audio);
    let resync = snapshot(&rt);
    server(&mut rt, resync);
    assert!(matches!(rt.state.dictation, Dictation::Transcribing { .. }));
    // The connection it went out on drops: nothing will answer.
    rt.update(|s, _| s.disconnected());
    rt.frame(1.0 / 60.0);
    assert!(matches!(rt.state.dictation, Dictation::Idle));
    assert!(rt.find("error-banner").is_some(), "the banner says why");

    // Stopped while disconnected: it waits in the outbox through failed
    // reconnects, goes out first on the next connection, and is answered.
    rt.update(|s, _| s.composer = rune::TextEdit::new(""));
    let req = dictate(&mut rt, &audio);
    rt.update(|s, _| s.disconnected());
    rt.frame(1.0 / 60.0);
    assert!(matches!(rt.state.dictation, Dictation::Transcribing { .. }));
    let reconnected = snapshot(&rt);
    server(&mut rt, reconnected);
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcription {
            req: Some(req),
            text: "queued words".into(),
        },
    );
    assert_eq!(rt.state.composer.text, "queued words");
    assert!(matches!(rt.state.dictation, Dictation::Idle));
}

#[test]
fn a_transcription_whose_answer_was_lost_unheard_ends() {
    let (mut rt, audio) = dictation_runtime("unheard");
    // Stopped while disconnected: it waits in the outbox.
    rt.update(|s, _| s.disconnected());
    dictate(&mut rt, &audio);
    // The next connection carried it, but dropped before any of its
    // messages were handled: its answer won't come.
    rt.update(|s, _| {
        s.answers_lost();
        s.disconnected();
    });
    rt.frame(1.0 / 60.0);
    assert!(matches!(rt.state.dictation, Dictation::Idle));
    assert!(rt.find("error-banner").is_some(), "the banner says why");
}

#[test]
fn cancelling_a_recording_sends_nothing() {
    let (mut rt, audio) = dictation_runtime("cancel");
    let before = sent(&rt).len();
    click(&mut rt, "dictate");
    let path = recorded(&rt, audio.len());
    click(&mut rt, "dictation-cancel");
    assert!(matches!(rt.state.dictation, Dictation::Idle));
    assert!(!path.exists(), "the recording is deleted");
    // The shortcut starts one while typing; Escape drops it.
    click(&mut rt, "composer-input");
    let shortcut = rune::KeyEvent {
        key: rune::Key::Text(" ".into()),
        mods: rune::Mods {
            shift: true,
            cmd: true,
            ctrl: true,
            ..Default::default()
        },
    };
    rt.key(shortcut);
    rt.frame(1.0 / 60.0);
    let path = recorded(&rt, audio.len());
    assert_eq!(rt.state.composer.text, "", "the shortcut types nothing");
    rt.key(rune::KeyEvent {
        key: rune::Key::Escape,
        mods: rune::Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert!(matches!(rt.state.dictation, Dictation::Idle));
    assert!(!path.exists());
    assert_eq!(sent(&rt).len(), before, "nothing was sent");
}

#[test]
fn settings_offer_the_dictation_language() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    click(&mut rt, "settings");
    let modal = rt.presented("modal").unwrap().0;
    rt.wheel(modal[0] + 100.0, modal[1] + 300.0, -5000.0);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(chosen(&rt, "set-dictation_language-"), "Detect by default");
    click(&mut rt, "set-dictation_language-nl");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetSetting {
            key: "dictation_language".into(),
            value: "nl".into()
        })
    );
}

#[test]
fn a_recording_shows_its_time_and_stops_at_two_minutes() {
    // The app as it runs: its poll keeps the time, its setup keeps this recorder.
    let (recorder, audio) = fake_recorder("timer");
    let mut rt = rune::App::new(burrow_ui::spec())
        .init(move || {
            let mut s = State::default();
            demo::load(&mut s);
            s.recorder = Some(recorder);
            s
        })
        .headless_runtime(
            (1280.0, 800.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
    rt.frame(0.0);
    click(&mut rt, "dictate");
    recorded(&rt, audio.len());
    for _ in 0..5 {
        rt.frame(1.0);
    }
    text_rect(&rt, "0:05");
    // Nearly two minutes in.
    rt.update(|s, _| {
        if let Dictation::Recording { since, .. } = &mut s.dictation {
            *since -= 114.0;
        }
    });
    for _ in 0..2 {
        rt.frame(1.0);
    }
    assert!(
        matches!(rt.state.dictation, Dictation::Transcribing { .. }),
        "sent at the cap: {:?}",
        rt.state.dictation
    );
    assert!(matches!(
        sent(&rt).last(),
        Some(ClientMsg::Transcribe { .. })
    ));
}

#[test]
fn the_recording_controls_fit_on_a_phone() {
    let mut rt = runtime_sized((360.0, 800.0));
    let (recorder, audio) = fake_recorder("phone");
    rt.update(move |s, _| s.recorder = Some(recorder));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "dictate");
    recorded(&rt, audio.len());
    // Let the row's layout motion settle.
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    let card = rt.presented("composer-card").unwrap().0;
    for key in [
        "attach",
        "composer-input",
        "dictation-timer",
        "dictation-cancel",
        "dictate",
        "send",
    ] {
        let (r, _) = rt.presented(key).unwrap_or_else(|| panic!("no {key}"));
        assert!(
            r[0] >= card[0] && r[0] + r[2] <= card[0] + card[2] + 0.5,
            "{key} {r:?} inside the composer {card:?}"
        );
    }
    let input = rt.presented("composer-input").unwrap().0;
    assert!(input[2] > 100.0, "room left to read the draft: {input:?}");
    rt.update(|s, _| s.cancel_dictation());
}

// ---------------------------------------------------------------- open threads and cached views

fn closed(rt: &Runtime<State>) -> Vec<String> {
    sent(rt)
        .into_iter()
        .filter_map(|m| match m {
            ClientMsg::CloseThread { thread } => Some(thread),
            _ => None,
        })
        .collect()
}

fn open(rt: &mut Runtime<State>, thread: &str) {
    let id = thread.to_string();
    rt.update(move |s, tx| s.open(&id, tx));
    rt.frame(1.0 / 60.0);
}

#[test]
fn threads_that_leave_the_screen_are_closed() {
    let mut rt = runtime();
    // A highlight opens its branch beside the root: both stay open.
    click(&mut rt, "hl-c-read");
    assert_eq!(rt.state.opened, ["c-read", "root"]);
    assert!(closed(&rt).is_empty());
    // Closing the split closes the root; its transcript is kept, unfollowed.
    rt.update(|s, _| s.close_split());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("pane-root").is_none());
    assert_eq!(closed(&rt), ["root"]);
    let kept = rt.state.model.transcript("root").unwrap();
    assert!(!kept.loaded && !kept.messages().is_empty());
    // Going on: each thread left is closed, the last few are kept.
    for t in ["c-done", "c-running", "c-needs"] {
        open(&mut rt, t);
    }
    assert_eq!(closed(&rt), ["root", "c-read", "c-done", "c-running"]);
    assert_eq!(rt.state.recent, ["c-running", "c-done", "c-read"]);
    assert!(
        rt.state.model.transcript("root").is_none(),
        "the oldest transcript is forgotten"
    );
    // A transcript that arrives after its thread was left isn't held.
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcript {
            thread: "c-error".into(),
            messages: demo::messages(),
        },
    );
    assert!(rt.state.model.transcript("c-error").is_none());
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcript {
            thread: "c-done".into(),
            messages: demo::messages(),
        },
    );
    let kept = rt.state.model.transcript("c-done").unwrap();
    assert!(!kept.loaded, "kept among the recent, but not followed");
}

#[test]
fn streaming_elsewhere_redraws_nothing() {
    use burrow_protocol::{DeltaKind, ServerEvent};
    let delta = |thread: &str, live_id: &str| ServerEvent::Delta {
        thread: thread.into(),
        live_id: live_id.into(),
        kind: DeltaKind::Text,
        text: "Streaming along".into(),
    };
    let mut rt = runtime();
    let commits = rt.stats.commits;
    // Every client gets every thread's streaming; this one isn't on screen.
    assert!(!server(&mut rt, delta("c-done", "msg_8#0")));
    assert!(!server(
        &mut rt,
        ServerEvent::ToolEvent {
            thread: "root".into(),
            name: "Bash".into(),
            summary: "ls".into(),
            done: false,
        }
    ));
    assert_eq!(rt.stats.commits, commits, "no view built");
    // The focused thread's streaming shows.
    assert!(server(&mut rt, delta("root", "msg_9#0")));
    text_rect(&rt, "Streaming along");
    // Opened mid-reply, the other thread shows what it streamed so far.
    open(&mut rt, "c-done");
    assert!(rt.find("live-msg_8#0").is_some());
}

#[test]
fn going_back_shows_the_kept_transcript_at_once() {
    let mut rt = runtime();
    open(&mut rt, "c-done");
    assert!(rt.find("md-m-reply").is_none());
    open(&mut rt, "root");
    assert!(
        rt.find("md-m-reply").is_some(),
        "drawn before the reload arrives"
    );
    assert!(sent(&rt).contains(&ClientMsg::OpenThread {
        thread: "root".into()
    }));
    assert_eq!(rt.state.pending_scroll, Some(("root".into(), None)));
    // The reload is followed again.
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcript {
            thread: "root".into(),
            messages: demo::messages(),
        },
    );
    assert!(rt.state.model.transcript("root").unwrap().loaded);
    assert!(rt.state.pending_scroll.is_none());
}

#[test]
fn an_out_of_step_tail_reopens_the_thread_on_screen() {
    let mut rt = runtime();
    let opens = |rt: &Runtime<State>| {
        sent(rt)
            .iter()
            .filter(|m| matches!(m, ClientMsg::OpenThread { thread } if thread == "root"))
            .count()
    };
    let before = opens(&rt);
    server(
        &mut rt,
        burrow_protocol::ServerEvent::TranscriptTail {
            thread: "root".into(),
            from: 40,
            messages: vec![],
        },
    );
    assert_eq!(opens(&rt), before + 1);
    assert!(rt.find("md-m-reply").is_some(), "still drawn meanwhile");
}

#[test]
fn a_rewritten_record_is_drawn_again() {
    let mut rt = runtime();
    let mut reply = demo::messages()[1].clone();
    reply.markdown = demo::REPLY.replace("Main aspects", "Key points");
    server(
        &mut rt,
        burrow_protocol::ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![reply],
        },
    );
    text_rect(&rt, "Key points");
    assert!(
        rt.elements().iter().all(|e| !e
            .text
            .as_deref()
            .is_some_and(|t| t.contains("Main aspects"))),
        "the old text is gone"
    );
}

#[test]
fn highlights_follow_their_threads() {
    let mut rt = runtime();
    let fill = |rt: &Runtime<State>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?}"))
            .fill
    };
    // The running branch finishes: its highlight takes its colour, unread.
    let running = fill(&rt, "hl-c-running");
    assert!(rt.find("dot-c-running").is_none());
    rt.update(|s, _| {
        edit_thread(s, "c-running", |t| {
            t.state = burrow_protocol::ThreadState::Idle;
            t.color = Some("teal".into());
            t.unread = true;
        })
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert_ne!(fill(&rt, "hl-c-running"), running);
    assert!(rt.find("dot-c-running").is_some(), "done & unread dot");
    // A new branch of the drawn reply gets its highlight.
    rt.update(|s, _| {
        let mut t = s.model.thread("c-read").unwrap().clone();
        t.id = "c-new".into();
        let a = t.anchor.as_mut().unwrap();
        a.start = demo::REPLY.find("Overall").unwrap();
        a.end = a.start + "Overall".len();
        put_thread(s, t);
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("hl-c-new").is_some());
    // A new colour for a finished branch (nothing else about it changes).
    let green = fill(&rt, "hl-c-read");
    rt.update(|s, _| edit_thread(s, "c-read", |t| t.color = Some("blue".into())));
    rt.frame(1.0 / 60.0);
    let blue = fill(&rt, "hl-c-read");
    assert_ne!(blue, green);
    // A flash lights it up.
    rt.update(|s, _| s.flash = Some(("c-read".into(), rune::time::now())));
    rt.frame(1.0 / 60.0);
    assert!(fill(&rt, "hl-c-read").a > blue.a);
}

#[test]
fn the_left_bar_follows_threads() {
    let mut rt = runtime();
    // Nothing running: the bar's trees are reused from build to build.
    rt.update(|s, _| {
        for id in ["c-running", "c-cp-run"] {
            edit_thread(s, id, |t| t.state = burrow_protocol::ThreadState::Idle);
        }
    });
    rt.frame(1.0 / 60.0);
    let in_bar = |rt: &Runtime<State>, needle: &str| {
        rt.elements().iter().any(|e| {
            e.path.contains("left-bar") && e.text.as_deref().is_some_and(|t| t.contains(needle))
        })
    };
    let fill = |rt: &Runtime<State>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key:?}"))
            .fill
    };
    rt.update(|s, _| edit_thread(s, "root", |t| t.title = Some("Renamed tree".into())));
    rt.frame(1.0 / 60.0);
    assert!(in_bar(&rt, "Renamed tree"));
    // A subtree opened, the group closed and opened again.
    assert!(rt.find("tree-c-done").is_none());
    click(&mut rt, "toggle-root");
    assert!(rt.find("tree-c-done").is_some());
    click(&mut rt, "topic-loose");
    assert!(rt.find("tree-root").is_none());
    click(&mut rt, "topic-loose");
    assert!(rt.find("tree-root").is_some());
    // A second root joins it, and takes the focus.
    rt.update(|s, _| {
        let mut t = s.model.thread("root").unwrap().clone();
        t.id = "root-2".into();
        t.tree_id = "root-2".into();
        t.title = Some("Another session".into());
        put_thread(s, t);
    });
    rt.frame(1.0 / 60.0);
    assert!(in_bar(&rt, "Another session"));
    let before = fill(&rt, "tree-root-2");
    open(&mut rt, "root-2");
    assert_ne!(fill(&rt, "tree-root-2"), before, "the focused row");
    // The search list follows the filter.
    rt.update(|s, _| s.tree_filter = rune::TextEdit::new("renamed"));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("tree-root").is_some() && rt.find("tree-root-2").is_none());
    rt.update(|s, _| s.tree_filter = rune::TextEdit::new("another"));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("tree-root").is_none() && rt.find("tree-root-2").is_some());
}

#[test]
fn a_running_highlight_pulses_in_steps() {
    // The app's own runtime: its `poll` drives the pulse.
    let mut rt = rune::App::new(burrow_ui::spec())
        .init(|| {
            let mut s = State::default();
            demo::load(&mut s);
            s
        })
        .headless_runtime(
            (1280.0, 800.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    let alpha = |rt: &Runtime<State>| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("hl-c-running"))
            .unwrap()
            .fill
            .a
    };
    let a0 = alpha(&rt);
    let commits = rt.stats.commits;
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    let n = rt.stats.commits - commits;
    assert!(
        (5..=10).contains(&n),
        "about 7.5 commits a second, not one per frame: {n}"
    );
    for _ in 0..24 {
        rt.frame(1.0 / 60.0);
    }
    assert_ne!(alpha(&rt), a0, "the pulse moved");
}

#[test]
fn the_theme_redraws_messages() {
    let mut rt = runtime();
    let color = |rt: &Runtime<State>| {
        rt.elements()
            .into_iter()
            .find(|e| e.text.as_deref().is_some_and(|t| t.contains("Overall")))
            .unwrap()
            .text_color
    };
    let dark = color(&rt);
    set_setting(&mut rt, "theme", "light");
    rt.frame(1.0 / 60.0);
    assert_ne!(color(&rt), dark);
}

#[test]
fn an_activity_follows_its_tool_results() {
    use burrow_protocol::{MessageKind, Role, ServerEvent};
    let mut rt = runtime();
    let command = format!("ls src\n{}echo the end", "echo one more line\n".repeat(60));
    let mut call = demo::messages()[1].clone();
    call.uuid = "m-call".into();
    call.kind = MessageKind::ToolUse {
        tool_use_id: "tu-1".into(),
        name: "Bash".into(),
        detail: Some(command.clone()),
        files: Vec::new(),
        line: None,
    };
    call.markdown = "Bash: ls src".into();
    let mut msgs = demo::messages();
    msgs.push(call);
    server(
        &mut rt,
        ServerEvent::Transcript {
            thread: "root".into(),
            messages: msgs,
        },
    );
    text_rect(&rt, "Bash \u{00b7} ls src echo one more line");
    let mut result = demo::messages()[1].clone();
    result.uuid = "m-result".into();
    result.role = Role::User;
    result.kind = MessageKind::ToolResult {
        tool_use_id: "tu-1".into(),
        is_error: false,
        line: None,
    };
    result.markdown = "lib.rs\nmain.rs".into();
    server(
        &mut rt,
        ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![result],
        },
    );
    text_rect(&rt, "Used 1 tool \u{00b7} Bash");
    // Opened, each step shows its command's first line and its result's.
    click(&mut rt, "activity-m-call");
    text_rect(&rt, "ls src \u{2026}");
    text_rect(&rt, "lib.rs main.rs");
    // A step opened shows the whole command, line by line.
    click(&mut rt, "step-m-call-0");
    // (It grows in over a few frames.)
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    let shown = text_rect(&rt, &command);
    assert!(shown[3] > 62.0 * 12.0, "all 62 lines have room: {shown:?}");
    text_rect(&rt, "lib.rs main.rs");
}

#[test]
fn the_reply_font_redraws_replies() {
    let mut rt = runtime();
    // Line height 24.5 in sans, 26 in serif, once the layout has settled.
    let height = |rt: &mut Runtime<State>, font: &str| {
        set_setting(rt, "reply_font", font);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        text_rect(rt, "Overall")[3]
    };
    let sans = height(&mut rt, "sans");
    let serif = height(&mut rt, "serif");
    assert!(serif > sans, "serif {serif}, sans {sans}");
    assert_eq!(height(&mut rt, "sans"), sans);
}

#[test]
fn a_prompt_shows_edit_as_soon_as_it_can_be_edited() {
    let mut rt = runtime();
    open(&mut rt, "c-read");
    let mut msgs = demo::messages();
    for m in &mut msgs {
        m.uuid.push_str("-c");
    }
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Transcript {
            thread: "c-read".into(),
            messages: msgs,
        },
    );
    // A passage branch's first prompt is its question about the passage:
    // no Edit.
    assert!(rt.find("md-m-prompt-c").is_some());
    assert!(rt.find("edit-m-prompt-c").is_none());
    // The same prompt in a checkpoint branch can be edited; the message
    // itself didn't change.
    let checkpoint = |rt: &mut Runtime<State>, on: bool| {
        rt.update(move |s, _| {
            edit_thread(s, "c-read", |t| t.anchor.as_mut().unwrap().checkpoint = on)
        });
        rt.frame(1.0 / 60.0);
    };
    checkpoint(&mut rt, true);
    assert!(rt.find("edit-m-prompt-c").is_some());
    checkpoint(&mut rt, false);
    assert!(rt.find("edit-m-prompt-c").is_none());
}

#[test]
fn an_empty_snapshot_empties_the_search_results() {
    let mut rt = runtime();
    rt.update(|s, _| {
        for id in ["c-running", "c-cp-run"] {
            edit_thread(s, id, |t| t.state = burrow_protocol::ThreadState::Idle);
        }
        s.tree_filter = rune::TextEdit::new("review");
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("tree-root").is_some());
    // A daemon with an empty store (a fresh data dir).
    let empty = burrow_protocol::ServerEvent::Snapshot {
        protocol: burrow_protocol::PROTOCOL_VERSION,
        threads: vec![],
        active: vec![],
        settings: rt.state.model.settings.clone(),
        features: vec![],
        topics: Vec::new(),
        statuses: Vec::new(),
        agent_models: Vec::new(),
        usage: Vec::new(),
    };
    server(&mut rt, empty);
    assert!(
        rt.find("tree-root").is_none(),
        "no row for a thread that is gone"
    );
}

fn opens(rt: &Runtime<State>, thread: &str) -> usize {
    sent(rt)
        .iter()
        .filter(|m| matches!(m, ClientMsg::OpenThread { thread: t } if t == thread))
        .count()
}

#[test]
fn a_thread_open_already_is_not_opened_again() {
    use burrow_protocol::ServerEvent;
    let mut rt = runtime();
    // A branch opens beside the root, which is open and loaded already.
    click(&mut rt, "hl-c-read");
    assert_eq!((opens(&rt, "c-read"), opens(&rt, "root")), (1, 0));
    // Its sibling: the root stays open.
    let id = "c-done".to_string();
    rt.update(move |s, tx| s.open_child(&id, tx));
    rt.frame(1.0 / 60.0);
    assert_eq!((opens(&rt, "c-done"), opens(&rt, "root")), (1, 0));
    // The thread on screen, shown again once loaded: nothing to send.
    server(
        &mut rt,
        ServerEvent::Transcript {
            thread: "c-done".into(),
            messages: vec![],
        },
    );
    let id = "c-done".to_string();
    rt.update(move |s, tx| s.open_child(&id, tx));
    rt.frame(1.0 / 60.0);
    assert_eq!(opens(&rt, "c-done"), 1);
    // A thread closed meanwhile is opened again.
    open(&mut rt, "c-read");
    open(&mut rt, "root");
    assert_eq!(opens(&rt, "root"), 1);
}

#[test]
fn what_is_on_screen_is_opened_once_per_connection() {
    let mut rt = runtime();
    // A Snapshot on the same connection (it fell behind) comes with fresh
    // copies of the transcripts it has open: nothing to ask for.
    let resync = snapshot(&rt);
    server(&mut rt, resync);
    assert_eq!(opens(&rt, "root"), 0);
    // Moving on while disconnected: the next connection opens the thread.
    rt.update(|s, _| s.disconnected());
    open(&mut rt, "c-done");
    assert_eq!(opens(&rt, "c-done"), 0);
    let reconnected = snapshot(&rt);
    server(&mut rt, reconnected);
    assert_eq!((opens(&rt, "c-done"), opens(&rt, "root")), (1, 0));
    assert_eq!(rt.state.opened, ["c-done"]);
}

/// The path of the topmost element under (x, y) that takes input.
fn top_at(rt: &Runtime<State>, x: f32, y: f32) -> String {
    rt.elements_at_with(x, y, rune::Pick::new().interactive(true))
        .first()
        .map(|p| p.path().to_string())
        .unwrap_or_default()
}

#[test]
fn the_split_header_stays_clickable_over_the_parents_conversation() {
    let mut rt = runtime();
    // The root sits at its end (stick bottom), so its first messages are
    // above the top of its conversation, where the split's header goes.
    let (x, y) = rt.find("hl-c-read").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    // While the panes slide into place, the conversation passes under the
    // header: its buttons stay on top, all over.
    for f in 0..30 {
        rt.frame(1.0 / 60.0);
        for key in ["split-close", "split-open-parent"] {
            let ([x, y, w, h], _) = rt.presented(key).unwrap();
            for (px, py) in [
                (x + w / 2.0, y + h / 2.0),
                (x + 2.0, y + 2.0),
                (x + w - 2.0, y + h - 2.0),
            ] {
                let top = top_at(&rt, px, py);
                assert!(
                    top.contains(key),
                    "frame {f}: {top:?} takes the pointer at ({px}, {py}) over {key}"
                );
            }
        }
    }
    // Right as the split opens, its close button closes it.
    let mut rt = runtime();
    click(&mut rt, "hl-c-read");
    assert_eq!(rt.state.split_parent.as_deref(), Some("root"));
    let (x, y) = rt.find("split-close").unwrap();
    let ([_, top, _, _], _) = rt.presented("scroll-root").unwrap();
    assert!(top < y, "the conversation is still under the header");
    click_at(&mut rt, x, y);
    assert_eq!(rt.state.split_parent, None, "the split closed");
}

/// A prompt's bubble (the Markdown's parent) and the bottom of its last
/// block, as laid out in the focused pane.
fn prompt_bubble(rt: &Runtime<State>, uuid: &str) -> ([f32; 4], f32) {
    let els = rt.elements();
    let md = els
        .iter()
        .find(|e| e.key.as_deref() == Some(&format!("md-{uuid}")))
        .unwrap_or_else(|| panic!("no Markdown for {uuid}"));
    let parent = md.path.rsplit_once('/').unwrap().0;
    let bubble = els.iter().find(|e| e.path == parent).unwrap();
    let blocks = format!("{}/", md.path);
    let last = els
        .iter()
        .filter(|e| {
            e.path
                .strip_prefix(&blocks)
                .is_some_and(|b| !b.contains('/'))
        })
        .map(|e| e.rect[1] + e.rect[3])
        .fold(f32::MIN, f32::max);
    (bubble.rect, last)
}

#[test]
fn a_prompt_bubble_holds_every_block_and_hugs_short_prompts() {
    // Several blocks, one a paragraph that wraps in the bubble.
    const LONG: &str = "Intro line.\n\n```rust\nfn x() -> u32 { 1 }\n```\n\nA closing paragraph after the code block, long enough to wrap onto a second line in the bubble when it is drawn at this width, and then some.\n\nLast line here.";
    for size in [(1280.0, 800.0), (390.0, 800.0)] {
        let mut rt = runtime_sized(size);
        let mut msgs = demo::messages();
        msgs[0].markdown = LONG.into();
        let mut short = msgs[0].clone();
        short.uuid = "m-short".into();
        short.markdown = "Thanks!".into();
        msgs.push(short);
        server(
            &mut rt,
            burrow_protocol::ServerEvent::Transcript {
                thread: "root".into(),
                messages: msgs,
            },
        );
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let ([x, y, w, h], last) = prompt_bubble(&rt, "m-prompt");
        // 11 px of padding under the last block, give or take rounding.
        assert!(
            y + h >= last + 10.5,
            "{size:?}: the bubble ends at {} above its last block's end {last}",
            y + h
        );
        assert!(w <= 620.0 && x + w <= size.0, "{size:?}: {w} wide at {x}");
        // The Edit button comes under the bubble, not over its text.
        let edit = rt.presented("edit-m-prompt").unwrap().0;
        assert!(
            edit[1] >= y + h,
            "{size:?}: Edit at {} over the bubble",
            edit[1]
        );
        // A short prompt's bubble fits its text, on the right.
        let ([sx, _, sw, _], _) = prompt_bubble(&rt, "m-short");
        assert!(sw < 120.0, "{size:?}: a one-word bubble is {sw} wide");
        assert!(
            (sx + sw - (x + w)).abs() < 0.5,
            "{size:?}: both bubbles end on the right"
        );
    }
}

#[test]
fn archiving_hides_a_tree_until_restored() {
    let mut rt = runtime();
    assert!(rt.find("archived-toggle").is_none(), "nothing archived yet");
    click(&mut rt, "archive");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetArchived {
            thread: "root".into(),
            archived: true
        })
    );
    // The daemon echoes it: the tree leaves the projects for Archived.
    rt.update(|s, _| edit_thread(s, "root", |t| t.archived = true));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("tree-root").is_none());
    assert!(
        rt.find("archived-root").is_none(),
        "Archived starts collapsed"
    );
    click(&mut rt, "archived-toggle");
    assert!(rt.find("archived-root").is_some());

    // Restore from the list (shown on hover)...
    let (x, y) = rt.find("archived-root").unwrap();
    rt.pointer_move(x, y);
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "restore-root");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetArchived {
            thread: "root".into(),
            archived: false
        })
    );
    // ...or from the open thread's header.
    click(&mut rt, "unarchive");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetArchived {
            thread: "root".into(),
            archived: false
        })
    );
    rt.update(|s, _| edit_thread(s, "root", |t| t.archived = false));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("tree-root").is_some());
    assert!(rt.find("archived-toggle").is_none());
}

#[test]
fn a_pinned_thread_is_listed_above_the_topics() {
    let mut rt = runtime();
    assert!(rt.find("pinned-root").is_none(), "nothing marked yet");
    click(&mut rt, "todo");
    let mark = |thread: &str, todo: bool| ClientMsg::SetTodo {
        thread: thread.into(),
        todo,
    };
    assert_eq!(sent(&rt).last(), Some(&mark("root", true)));
    // The daemon echoes it: listed under Pinned, above its tree.
    rt.update(|s, _| edit_thread(s, "root", |t| t.todo = true));
    rt.frame(1.0 / 60.0);
    let (_, todo_y) = rt.find("pinned-root").expect("listed under Pinned");
    let (_, tree_y) = rt.find("tree-root").expect("still in its group");
    assert!(todo_y < tree_y);
    // Clearing it: from the header, or from the right-click menu.
    click(&mut rt, "todo");
    assert_eq!(sent(&rt).last(), Some(&mark("root", false)));
    right_click(&mut rt, "tree-root");
    click(&mut rt, "menu-todo");
    assert_eq!(sent(&rt).last(), Some(&mark("root", false)));
    rt.update(|s, _| edit_thread(s, "root", |t| t.todo = false));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("pinned-root").is_none());

    // A branch from the menu, too.
    right_click(&mut rt, "card-c-read");
    click(&mut rt, "menu-todo");
    assert_eq!(sent(&rt).last(), Some(&mark("c-read", true)));
}

#[test]
fn recent_lists_the_threads_opened_last() {
    let mut rt = runtime();
    assert!(rt.find("recent-root").is_none(), "nothing opened yet");
    rt.update(|s, tx| {
        s.model
            .features
            .push(burrow_protocol::features::VISITS.into());
        s.open_child("c-read", tx);
    });
    let visit = ClientMsg::Visit {
        thread: "c-read".into(),
    };
    assert!(sent(&rt).contains(&visit));
    // The daemon's echo: the branch has its own row, also when it is pinned.
    rt.update(|s, _| {
        edit_thread(s, "root", |t| t.visited_at = 1);
        edit_thread(s, "c-read", |t| {
            t.visited_at = 2;
            t.todo = true;
        });
    });
    rt.frame(1.0 / 60.0);
    let y = |key: &str| rt.find(key).unwrap_or_else(|| panic!("no {key}")).1;
    assert!(y("pinned-c-read") < y("recent-c-read"));
    assert!(y("recent-c-read") < y("recent-root"));
    assert!(y("recent-root") < y("tree-root"));
    click(&mut rt, "recent-root");
    assert_eq!(rt.state.focused(), Some("root"));
}

#[test]
fn a_search_shows_ages_under_topics_and_clears() {
    let mut rt = topic_runtime((1600.0, 1000.0));
    assert!(rt.find("tree-filter-clear").is_none());
    rt.update(|s, _| s.tree_filter = rune::TextEdit::new("torn write"));
    rt.frame(1.0 / 60.0);
    let y = |rt: &Runtime<State>, key: &str| rt.find(key).map(|r| r.1);
    assert!(y(&rt, "match-topic-storage").unwrap() < y(&rt, "tree-root").unwrap());
    click(&mut rt, "tree-filter-clear");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.tree_filter.text.is_empty());
    assert!(y(&rt, "tree-filter-clear").is_none() && y(&rt, "match-topic-storage").is_none());
}

fn queue(rt: &mut Runtime<State>, entries: &[(&str, &str)]) {
    let queued = entries
        .iter()
        .map(|(id, text)| burrow_protocol::QueuedMessage {
            id: id.to_string(),
            text: text.to_string(),
            attachments: Vec::new(),
            refine: false,
            skip_wait: false,
        })
        .collect();
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            t.state = burrow_protocol::ThreadState::Running;
            t.queued = queued;
        })
    });
    // The composer grows to its new size over a few frames.
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
    }
}

#[test]
fn queued_replies_show_above_the_composer_and_can_be_taken_back() {
    let mut rt = runtime();
    queue(&mut rt, &[("q1", "First queued"), ("q2", "Second queued")]);
    assert!(rt.find("queued-q1").is_some() && rt.find("queued-q2").is_some());
    let _ = text_rect(&rt, "Second queued");
    // The agent can't take it into the turn: the button says it stops it.
    let _ = text_rect(&rt, "Stop and send");
    rt.update(|s, _| edit_thread(s, "root", |t| t.steerable = true));
    rt.frame(1.0 / 60.0);
    let has = |rt: &Runtime<State>, needle: &str| {
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.contains(needle)))
    };
    assert!(has(&rt, "Send now") && !has(&rt, "Stop and send"));

    click(&mut rt, "queued-now-q2");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SendQueuedNow {
            thread: "root".into(),
            id: "q2".into()
        })
    );

    click(&mut rt, "queued-cancel-q2");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::RemoveQueued {
            thread: "root".into(),
            id: "q2".into()
        })
    );

    // Edit: into the composer once the daemon confirms it wasn't sent,
    // before what is being written there.
    rt.update(|s, _| s.composer = rune::TextEdit::new("a draft"));
    click(&mut rt, "queued-edit-q1");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::RemoveQueued {
            thread: "root".into(),
            id: "q1".into()
        })
    );
    assert_eq!(rt.state.composer.text, "a draft");
    let req = rt.state.queued_edits[0].0;
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Ack {
            req: Some(req),
            thread: None,
        },
    );
    assert_eq!(rt.state.composer.text, "First queued\n\na draft");

    // Already sent: nothing comes back.
    queue(&mut rt, &[("q3", "Gone")]);
    click(&mut rt, "queued-edit-q3");
    let req = rt.state.queued_edits[0].0;
    server(
        &mut rt,
        burrow_protocol::ServerEvent::Error {
            req: Some(req),
            code: burrow_protocol::ErrorCode::NotFound,
            message: "not found: queued message (already sent?)".into(),
            thread: None,
        },
    );
    assert!(rt.state.queued_edits.is_empty());
    assert_eq!(rt.state.composer.text, "First queued\n\na draft");
}

#[test]
fn stop_puts_the_queued_replies_back_in_the_composer() {
    let mut rt = runtime();
    queue(&mut rt, &[("q1", "One"), ("q2", "Two")]);

    rt.update(|s, _| s.composer = rune::TextEdit::new("draft"));
    click(&mut rt, "interrupt");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::Interrupt {
            thread: "root".into()
        })
    );
    assert_eq!(rt.state.composer.text, "One\n\nTwo\n\ndraft");
}

/// A queued reply's files come back with its text: by Edit, and by Stop.
#[test]
fn queued_replies_keep_their_files() {
    let mut rt = runtime();
    let q = |id: &str, text: &str, files: &[&str]| burrow_protocol::QueuedMessage {
        id: id.into(),
        text: text.into(),
        attachments: files.iter().map(|f| f.to_string()).collect(),
        refine: false,
        skip_wait: false,
    };
    let queued = vec![
        q("q1", "", &["/tmp/shot.png"]),
        q("q2", "And this", &["/tmp/a.txt", "/tmp/shot.png"]),
    ];
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            t.state = burrow_protocol::ThreadState::Running;
            t.queued = queued;
        })
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    // An image-only reply is named by its files.
    let _ = text_rect(&rt, "1 file");
    click(&mut rt, "queued-edit-q1");
    let req = rt.state.queued_edits[0].0;
    server(
        &mut rt,
        ServerEvent::Ack {
            req: Some(req),
            thread: None,
        },
    );
    assert_eq!(rt.state.attachments, ["/tmp/shot.png"]);
    assert_eq!(rt.state.composer.text, "");

    click(&mut rt, "interrupt");
    assert_eq!(rt.state.composer.text, "And this");
    assert_eq!(rt.state.attachments, ["/tmp/shot.png", "/tmp/a.txt"]);
}

/// A 1×1 PNG.
const PNG_1PX: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

/// A prompt's images: thumbnails asked for as its messages arrive, drawn
/// once they come, and one shown whole on a click.
#[test]
fn prompt_images_show_as_thumbnails() {
    let mut rt = runtime();
    let mut m = demo::messages()[0].clone();
    m.uuid = "m-pic".into();
    m.markdown = "What is in this picture?".into();
    m.images = vec![burrow_protocol::ImageRef {
        media_type: "image/png".into(),
    }];
    server(
        &mut rt,
        ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![m],
        },
    );
    let asked = sent(&rt)
        .into_iter()
        .rev()
        .find(|m| matches!(m, ClientMsg::GetImage { .. }));
    assert_eq!(
        asked,
        Some(ClientMsg::GetImage {
            thread: "root".into(),
            message: "m-pic".into(),
            index: 0,
            max_px: Some(192),
        })
    );
    let n = sent(&rt).len();
    // Asked once: another update doesn't ask again.
    server(
        &mut rt,
        ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![],
        },
    );
    assert_eq!(sent(&rt).len(), n);

    let req = last_req(&rt);
    let image = |req, max_px| ServerEvent::Image {
        req: Some(req),
        thread: "root".into(),
        message: "m-pic".into(),
        index: 0,
        max_px,
        media_type: "image/png".into(),
        data: PNG_1PX.into(),
    };
    assert!(server(&mut rt, image(req, Some(192))));
    let key = (
        "root".to_string(),
        "m-pic".to_string(),
        Pic::Index(0),
        false,
    );
    assert!(rt.state.images.get(&key).is_some());
    assert!(rt.find("img-m-pic-0").is_some());

    click(&mut rt, "img-m-pic-0");
    assert!(matches!(
        sent(&rt).last(),
        Some(ClientMsg::GetImage { max_px: None, .. })
    ));
    assert!(rt.find("image-viewer").is_some());
    let req = last_req(&rt);
    assert!(server(&mut rt, image(req, None)));
    click(&mut rt, "image-viewer");
    assert!(rt.find("image-viewer").is_none());
}

/// A tool result's images (a screenshot, an image file Claude read) show
/// under the activity, folded or not: fetched as larger previews, and one
/// shown whole on a click.
#[test]
fn tool_result_images_show_under_the_activity() {
    use burrow_protocol::{MessageKind, Role};
    let mut rt = runtime();
    let mut call = demo::messages()[1].clone();
    call.uuid = "m-call".into();
    call.kind = MessageKind::ToolUse {
        tool_use_id: "tu-1".into(),
        name: "Read".into(),
        detail: None,
        files: Vec::new(),
        line: None,
    };
    call.markdown = "Read: shot.png".into();
    let mut result = demo::messages()[1].clone();
    result.uuid = "m-shot".into();
    result.role = Role::User;
    result.kind = MessageKind::ToolResult {
        tool_use_id: "tu-1".into(),
        is_error: false,
        line: None,
    };
    result.markdown = String::new();
    result.images = vec![burrow_protocol::ImageRef {
        media_type: "image/png".into(),
    }];
    server(
        &mut rt,
        ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![call, result],
        },
    );
    let asked = sent(&rt)
        .into_iter()
        .rev()
        .find(|m| matches!(m, ClientMsg::GetImage { .. }));
    assert_eq!(
        asked,
        Some(ClientMsg::GetImage {
            thread: "root".into(),
            message: "m-shot".into(),
            index: 0,
            max_px: Some(720),
        })
    );
    // Its place shows while it comes, with the steps folded.
    assert!(rt.find("timg-m-shot-0").is_some());
    let req = last_req(&rt);
    assert!(server(
        &mut rt,
        ServerEvent::Image {
            req: Some(req),
            thread: "root".into(),
            message: "m-shot".into(),
            index: 0,
            max_px: Some(720),
            media_type: "image/png".into(),
            data: PNG_1PX.into(),
        }
    ));
    let key = (
        "root".to_string(),
        "m-shot".to_string(),
        Pic::Index(0),
        false,
    );
    assert!(rt.state.images.get(&key).is_some());
    // Once decoded it takes its own size: let the layout settle.
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "timg-m-shot-0");
    assert!(matches!(
        sent(&rt).last(),
        Some(ClientMsg::GetImage { max_px: None, .. })
    ));
    assert!(rt.find("image-viewer").is_some());
}

/// An image file a reply shows (`![alt](path)`): fetched from the daemon,
/// drawn in the text at its own shape once decoded, shown whole on a click.
/// One that is gone leaves its alt text, without an error; web images
/// aren't loaded.
#[test]
fn image_files_in_a_reply_show_in_its_text() {
    use base64::Engine;
    let mut rt = runtime();
    let mut m = demo::messages()[1].clone();
    m.uuid = "m-fig".into();
    m.markdown = "Look:\n\n![Front](/w/front.png)\n\n![Gone](gone.png)\n\n\
                  ![Web](https://x.org/a.png)"
        .into();
    server(
        &mut rt,
        ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![m],
        },
    );
    let asked: Vec<String> = sent(&rt)
        .into_iter()
        .filter_map(|m| match m {
            ClientMsg::GetLinkedImage {
                src,
                max_px: Some(_),
                ..
            } => Some(src),
            _ => None,
        })
        .collect();
    assert_eq!(asked, ["/w/front.png", "gone.png"]);
    // Drawn 300×100 points: its own size, narrower than the text.
    let shown = |rt: &Runtime<State>| {
        rt.elements()
            .into_iter()
            .map(|e| e.rect)
            .find(|r| (r[2], r[3]) == (300.0, 100.0))
    };
    assert_eq!(shown(&rt), None);
    let last = last_req(&rt);
    server(
        &mut rt,
        ServerEvent::Error {
            req: Some(last),
            code: burrow_protocol::ErrorCode::NotFound,
            message: "image file not found".into(),
            thread: None,
        },
    );
    assert_eq!(rt.state.error, None);
    // A 300×100 picture.
    let png = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/wide.png")).unwrap();
    let answer = |req| ServerEvent::LinkedImage {
        req: Some(req),
        media_type: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(&png),
    };
    assert!(server(&mut rt, answer(last - 1)));
    // It is decoded off this thread, after the message was drawn with its
    // bytes there: the message is drawn again all the same.
    for _ in 0..200 {
        if shown(&rt).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        rt.invalidate();
        rt.frame(1.0 / 60.0);
    }
    let [x, y, w, h] = shown(&rt).expect("the picture is drawn");
    rt.pointer_down(x + w / 2.0, y + h / 2.0);
    rt.pointer_up(x + w / 2.0, y + h / 2.0);
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    assert!(matches!(
        sent(&rt).last(),
        Some(ClientMsg::GetLinkedImage { src, max_px: None, .. }) if src == "/w/front.png"
    ));
    assert!(rt.find("image-viewer").is_some());
}

/// Image files referenced via links, inline code, or bare paths show as a
/// preview strip under the reply once decoded; missing files fail silently
/// without a placeholder or error banner; clicking opens the viewer.
#[test]
fn referenced_image_files_show_in_preview_strip() {
    use base64::Engine;
    let mut rt = runtime();
    let mut m = demo::messages()[1].clone();
    m.uuid = "m-ref".into();
    m.markdown = "Saved [chart](file:///w/chart.png), `out/gone.png`, and /w/bare.png.\n\n\
                  ```sh\ncp /w/codeblock.png /w/x.png\n```"
        .into();
    server(
        &mut rt,
        ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![m],
        },
    );
    let asked: Vec<String> = sent(&rt)
        .into_iter()
        .filter_map(|m| match m {
            ClientMsg::GetLinkedImage {
                src,
                max_px: Some(_),
                ..
            } => Some(src),
            _ => None,
        })
        .collect();
    assert_eq!(asked, ["file:///w/chart.png", "out/gone.png", "/w/bare.png"]);
    // Nothing rendered before decoding (no placeholder boxes).
    assert!(rt.find("rimg-m-ref-0").is_none());
    let last = last_req(&rt);
    // out/gone.png fails silently.
    server(
        &mut rt,
        ServerEvent::Error {
            req: Some(last - 1),
            code: burrow_protocol::ErrorCode::NotFound,
            message: "image file not found".into(),
            thread: None,
        },
    );
    assert_eq!(rt.state.error, None);
    let png = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/wide.png")).unwrap();
    let answer = |req| ServerEvent::LinkedImage {
        req: Some(req),
        media_type: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(&png),
    };
    assert!(server(&mut rt, answer(last - 2)));
    for _ in 0..200 {
        if rt.find("rimg-m-ref-0").is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        rt.invalidate();
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("rimg-m-ref-0").is_some(), "preview strip rendered");
    assert!(rt.find("rimg-m-ref-1").is_none(), "missing/pending omitted");
    click(&mut rt, "rimg-m-ref-0");
    assert!(matches!(
        sent(&rt).last(),
        Some(ClientMsg::GetLinkedImage { src, max_px: None, .. }) if src == "file:///w/chart.png"
    ));
    assert!(rt.find("image-viewer").is_some());
}

fn right_click(rt: &mut Runtime<State>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key:?}"));
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
}

fn archived(thread: &str) -> ClientMsg {
    ClientMsg::SetArchived {
        thread: thread.into(),
        archived: true,
    }
}

#[test]
fn right_click_archives_a_thread() {
    // On a highlight in the parent: the to-do is ticked off.
    let mut rt = runtime();
    right_click(&mut rt, "hl-c-done");
    assert!(rt.find("menu-open").is_some(), "the thread menu opens");
    click(&mut rt, "menu-archive");
    assert_eq!(sent(&rt).last(), Some(&archived("c-done")));
    assert!(rt.state.thread_menu.is_none(), "and closes");
    assert_eq!(rt.state.focused(), Some("root"), "staying in the parent");

    // On a right bar card, a checkpoint chip, a left bar row.
    for (key, thread) in [
        ("card-c-read", "c-read"),
        ("hl-c-cp-done", "c-cp-done"),
        ("tree-root", "root"),
    ] {
        right_click(&mut rt, key);
        click(&mut rt, "menu-archive");
        assert_eq!(sent(&rt).last(), Some(&archived(thread)), "{key}");
    }

    // An archived one offers Restore.
    rt.update(|s, _| edit_thread(s, "c-done", |t| t.archived = true));
    rt.frame(1.0 / 60.0);
    right_click(&mut rt, "hl-c-done");
    assert!(rt.find("menu-archive").is_none());
    click(&mut rt, "menu-restore");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetArchived {
            thread: "c-done".into(),
            archived: false
        })
    );

    // Plain text next to a highlight, nothing selected: no menu.
    let r = text_rect(&rt, "moves session storage");
    rt.secondary_down(r[0] + 3.0, r[1] + 10.0);
    rt.secondary_up(r[0] + 3.0, r[1] + 10.0);
    rt.frame(1.0 / 60.0);
    assert!(rt.state.thread_menu.is_none());
    // With text selected, its Copy (the menu stands in for the text's own).
    rt.update(|s, _| s.selected_text = Some("session storage".into()));
    rt.secondary_down(r[0] + 3.0, r[1] + 10.0);
    rt.secondary_up(r[0] + 3.0, r[1] + 10.0);
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("menu-copy").is_some());
}

#[test]
fn up_and_mark_can_archive_the_branch() {
    let mut rt = runtime();
    rt.update(|s, tx| s.open("c-done", tx));
    rt.frame(1.0 / 60.0);
    // The plain buttons still just go.
    click(&mut rt, "up");
    assert_eq!(rt.state.focused(), Some("root"));
    assert!(!sent(&rt).contains(&archived("c-done")));

    rt.update(|s, tx| s.open("c-done", tx));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "up-more");
    click(&mut rt, "menu-up-archive");
    assert_eq!(rt.state.focused(), Some("root"));
    assert!(sent(&rt).contains(&archived("c-done")));

    rt.update(|s, tx| s.open("c-read", tx));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "mark-more");
    click(&mut rt, "menu-mark-archive");
    assert_eq!(rt.state.focused(), Some("root"));
    assert!(sent(&rt).contains(&archived("c-read")));
    assert!(sent(&rt).contains(&ClientMsg::SetMarked {
        thread: "c-read".into(),
        on: true
    }));
}

/// The background tasks panel: above the composer while a thread has
/// tasks, open while one runs, folded and unfolded by its header.
#[test]
fn background_tasks_show_above_the_composer() {
    let mut rt = runtime();
    assert!(rt.find("tasks").is_none());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    rt.update(|s, _| edit_thread(s, "root", |t| t.tasks = demo::tasks(now)));
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("tasks-toggle").is_some());
    assert!(rt.find("task-w1").is_some(), "open while tasks run");
    let _ = text_rect(&rt, "2 running");
    let _ = text_rect(&rt, "Up next: Report");
    let _ = text_rect(&rt, "Verify 1/3");
    click(&mut rt, "tasks-toggle");
    assert!(rt.find("task-w1").is_none(), "folded");
    click(&mut rt, "tasks-toggle");
    assert!(rt.find("task-w1").is_some());

    // All over: folded unless opened by hand.
    rt.update(|s, _| {
        s.tasks_open.clear();
        edit_thread(s, "root", |t| {
            for task in &mut t.tasks {
                task.status = burrow_protocol::TaskStatus::Completed;
                task.ended_at.get_or_insert(now);
            }
        })
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("tasks-toggle").is_some());
    assert!(rt.find("task-w1").is_none());
    let _ = text_rect(&rt, "4 done");
}

/// The plan panel: hidden without a plan; folded to "Plan done/total" and
/// the current step, unfolded by its header to every step; folded again
/// once all is done and no turn runs.
#[test]
fn the_plan_shows_above_the_composer() {
    let mut rt = runtime();
    assert!(rt.find("plan").is_none());
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            t.plan = demo::plan();
            t.state = burrow_protocol::ThreadState::Running;
        })
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("plan-toggle").is_some());
    let _ = text_rect(&rt, "2/5");
    let _ = text_rect(&rt, "Working out the buffer tank size");
    assert!(rt.find("plan-current").is_some(), "folded at first");
    assert!(rt.find("plan-step-0").is_none());
    click(&mut rt, "plan-toggle");
    for i in 0..5 {
        assert!(rt.find(&format!("plan-step-{i}")).is_some(), "step {i}");
    }
    let _ = text_rect(&rt, "Check the subsidy rules");
    assert!(rt.find("plan-current").is_none());
    click(&mut rt, "plan-toggle");
    assert!(rt.find("plan-step-0").is_none(), "folded");
    click(&mut rt, "plan-toggle");
    assert!(rt.find("plan-step-0").is_some());

    // All done and the turn over: folded, though it was open.
    rt.update(|s, _| {
        edit_thread(s, "root", |t| {
            for step in &mut t.plan {
                step.status = burrow_protocol::PlanStatus::Completed;
            }
            t.state = burrow_protocol::ThreadState::Idle;
        })
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    let _ = text_rect(&rt, "5/5");
    assert!(rt.find("plan-step-0").is_none());
    assert!(rt.find("plan-current").is_none(), "no step left");

    // An empty plan: no panel.
    rt.update(|s, _| edit_thread(s, "root", |t| t.plan.clear()));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("plan").is_none());
}

#[test]
fn a_pasted_screenshot_is_attached_and_text_still_pastes() {
    let data = std::env::temp_dir().join(format!("burrow-ui-paste-{}", std::process::id()));
    // SAFETY: no other test reads or writes BURROW_DATA_DIR.
    unsafe { std::env::set_var("BURROW_DATA_DIR", &data) };
    let mut rt = runtime();
    click(&mut rt, "composer-input");
    let png = rune::clipboard::ClipboardImage::from_rgba(1, 1, &[255, 0, 0, 255]).unwrap();
    rt.paste_content(rune::ClipboardContent::default().with_image(png));
    rt.frame(1.0 / 60.0);
    let attached = rt.state.attachments.clone();
    assert_eq!(attached.len(), 1, "{attached:?}");
    assert!(attached[0].starts_with(data.join("uploads").to_str().unwrap()));
    assert!(attached[0].ends_with(".png"));
    assert!(std::fs::read(&attached[0]).unwrap().starts_with(b"\x89PNG"));
    assert_eq!(rt.state.composer.text, "");

    rt.paste("plain words");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.composer.text, "plain words");
    assert_eq!(rt.state.attachments.len(), 1);
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn each_thread_keeps_its_own_draft() {
    let mut rt = runtime();
    rt.update(|s, tx| s.open("root", tx));
    rt.update(|s, _| {
        s.composer = rune::TextEdit::new("Half a thought");
        s.attachments = vec!["/tmp/shot.png".into()];
    });
    rt.update(|s, tx| s.open("c-read", tx));
    assert_eq!(rt.state.composer.text, "", "another thread starts empty");
    assert!(rt.state.attachments.is_empty());
    rt.update(|s, _| s.composer = rune::TextEdit::new("Something else"));
    rt.update(|s, tx| s.open("root", tx));
    assert_eq!(rt.state.composer.text, "Half a thought");
    assert_eq!(rt.state.attachments, vec!["/tmp/shot.png".to_string()]);
    rt.update(|s, tx| s.open("c-read", tx));
    assert_eq!(rt.state.composer.text, "Something else");

    // A pending branch comes back with its draft.
    rt.update(|s, tx| s.open("root", tx));
    click(&mut rt, "checkpoint");
    rt.update(|s, _| s.composer = rune::TextEdit::new("Branch question"));
    rt.update(|s, tx| s.open("c-read", tx));
    assert!(rt.state.branch.is_none());
    rt.update(|s, tx| s.open("root", tx));
    assert_eq!(rt.state.composer.text, "Branch question");
    assert_eq!(
        rt.state.branch,
        Some(burrow_ui::PendingBranch::Checkpoint {
            parent: "root".into(),
            at: None,
        })
    );

    // A new session's page has its own draft too.
    rt.update(|s, tx| s.begin_new_root("/home/me/project".into(), tx));
    assert_eq!(rt.state.composer.text, "");
    rt.update(|s, _| s.composer = rune::TextEdit::new("Start the parser"));
    rt.update(|s, _| s.cancel_new_root());
    assert_eq!(rt.state.composer.text, "Branch question");
    rt.update(|s, tx| s.begin_new_root("/home/me/project".into(), tx));
    assert_eq!(rt.state.composer.text, "Start the parser");

    // Sending empties it for good.
    rt.update(|s, tx| s.open("c-read", tx));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    rt.update(|s, tx| s.open("root", tx));
    rt.update(|s, tx| s.open("c-read", tx));
    assert_eq!(rt.state.composer.text, "");
}

/// Where the prompt's first and last words are drawn, and their bubble's
/// size with them.
fn prompt_rects(rt: &Runtime<State>) -> [[f32; 4]; 2] {
    [text_rect(rt, "Fix the"), text_rect(rt, "tests pass")]
}

#[test]
fn a_new_session_keeps_its_prompt_in_place_when_it_opens() {
    let long = "and keep going until every one of them is green ".repeat(6);
    for prompt in [
        "Fix the parser until the tests pass".to_string(),
        format!("Fix the `parser` {long} so the tests pass"),
        format!("Fix the **parser**:\n\n- read it\n- {long}\n\nuntil the tests pass"),
        format!(
            "Fix the /{} file until the tests pass",
            "long-name".repeat(20)
        ),
    ] {
        for width in [390.0, 1130.0, 1280.0, 1900.0] {
            let mut rt = runtime_sized((width, 900.0));
            rt.update(|s, tx| s.begin_new_root("/home/me/b".into(), tx));
            rt.update(|s, _| s.composer = rune::TextEdit::new(&prompt));
            rt.frame(1.0 / 60.0);
            click(&mut rt, "send");
            let before = prompt_rects(&rt);
            assert!(rt.find("opening-prompt").is_some());
            let r = last_req(&rt);
            let mut t = rt.state.model.thread("root").unwrap().clone();
            t.id = "new".into();
            t.tree_id = "new".into();
            t.state = burrow_protocol::ThreadState::Running;
            reply(&mut rt, ServerEvent::ThreadUpdated { thread: t });
            let ack = ServerEvent::Ack {
                req: Some(r),
                thread: Some("new".into()),
            };
            rt.update(|s, tx| {
                s.apply(&burrow_protocol::ServerMsg { seq: 1, event: ack }, tx);
            });
            // From the first frame the session itself draws it.
            for frame in 0..30 {
                rt.frame(1.0 / 60.0);
                assert!(rt.find("opening-prompt").is_none());
                assert_eq!(
                    prompt_rects(&rt),
                    before,
                    "frame {frame}, {width} wide: {prompt:.40}"
                );
            }
        }
    }
}

#[test]
fn a_sent_message_shows_at_once_until_the_thread_has_it() {
    let mut rt = runtime();
    rt.update(|s, _| s.composer = rune::TextEdit::new("And the tests?"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    let r = last_req(&rt);
    // Before any answer: the prompt and the waiting dots.
    let key = format!("sending-{r}");
    assert!(rt.find(&key).is_some(), "shown at once");
    text_rect(&rt, "And the tests?");
    // Taken, while the agent resumes: still shown.
    reply(
        &mut rt,
        ServerEvent::Ack {
            req: Some(r),
            thread: None,
        },
    );
    assert!(rt.find(&key).is_some());
    // The thread's own copy replaces it.
    let mut prompt = demo::messages()[0].clone();
    prompt.uuid = "m-sent".into();
    prompt.markdown = "And the tests?".into();
    reply(
        &mut rt,
        ServerEvent::MessagesAppended {
            thread: "root".into(),
            messages: vec![prompt],
        },
    );
    assert!(rt.find(&key).is_none(), "replaced");
    assert!(rt.find("md-m-sent").is_some());
    assert!(rt.state.sending.is_empty());
}

#[test]
fn a_refused_message_goes_back_to_the_composer() {
    let mut rt = runtime();
    rt.update(|s, _| s.composer = rune::TextEdit::new("And the tests?"));
    rt.frame(1.0 / 60.0);
    click(&mut rt, "send");
    let r = last_req(&rt);
    reply(
        &mut rt,
        ServerEvent::Error {
            req: Some(r),
            code: burrow_protocol::ErrorCode::Backend,
            message: "claude could not start".into(),
            thread: None,
        },
    );
    assert!(rt.find(&format!("sending-{r}")).is_none());
    assert_eq!(rt.state.composer.text, "And the tests?");
}

/// A comment in a message without branches still opens on a click.
#[test]
fn clicking_a_comment_opens_it_without_branches_in_the_message() {
    let mut rt = runtime();
    // The prompt has no branches (its text, not the left bar's row).
    let r = rt
        .elements()
        .into_iter()
        .find(|e| e.path.contains("md-m-prompt") && e.text.is_some())
        .expect("the prompt's text")
        .rect;
    let y = r[1] + r[3] / 2.0;
    drag(&mut rt, (r[0] + 1.0, y), (r[0] + 60.0, y));
    click(&mut rt, "comment-btn");
    click(&mut rt, "comment-done");
    let id = rt.state.comments[0].id;
    let (x, y) = rt.find(&format!("cm-{id}")).unwrap();
    click_at(&mut rt, x, y);
    assert_eq!(rt.state.comment_edit.as_ref().map(|e| e.id), Some(id));
}

/// A ```mermaid fence in a reply draws as a diagram, not as its source.
#[test]
fn mermaid_fences_render_as_diagrams() {
    let mut rt = runtime();
    rt.update(|s, _| {
        put_list_reply(
            s,
            "Here is the flow:\n\n```mermaid\nflowchart LR\n  Start --> Finish\n```\n",
        )
    });
    rt.frame(2.0 / 60.0);
    rt.frame(3.0 / 60.0);
    let els = rt.elements();
    assert!(
        els.iter().any(|e| e.key.as_deref() == Some("diagram")),
        "no diagram element"
    );
    assert!(
        !els.iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.contains("-->"))),
        "the diagram's source is drawn as text"
    );
}

/// Editors that only note what they were asked to open, and the note.
fn fake_editors(rt: &mut Runtime<State>) -> std::rc::Rc<std::cell::RefCell<Vec<String>>> {
    let ran = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let note = ran.clone();
    rt.update(move |s, _| {
        s.editors = burrow_ui::editor::Editors::with(&|b| ["code", "kate"].contains(&b), None);
        s.editors.run = std::rc::Rc::new(move |l| {
            note.borrow_mut().push(l.argv.join(" "));
            Ok(())
        });
    });
    rt.frame(1.0 / 60.0);
    ran
}

/// A repository in a fresh folder with a worktree, and `root`'s agent in
/// the worktree: (the folder, the repository, the worktree).
fn in_a_worktree(rt: &mut Runtime<State>) -> (std::path::PathBuf, String, String) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("burrow-editor-{}-{n}", std::process::id()));
    let (main, wt) = (dir.join("app"), dir.join("app/wt/fix-login"));
    std::fs::create_dir_all(wt.join("src")).unwrap();
    for f in [
        wt.join("src/a.rs"),
        main.join("shot.png"),
        wt.join("page.html"),
    ] {
        std::fs::write(f, "x").unwrap();
    }
    let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let w = burrow_protocol::Workspace {
        folder: s(&wt),
        main: Some(s(&main)),
        others: vec![s(&dir)],
        files: vec![s(&wt.join("src/a.rs"))],
    };
    let cwd = s(&main);
    rt.update(move |st, _| {
        edit_thread(st, "root", |t| {
            t.cwd = cwd;
            t.workspace = Some(w);
        })
    });
    rt.frame(1.0 / 60.0);
    (dir, s(&main), s(&wt))
}

#[test]
fn the_editor_button_opens_where_the_agent_works() {
    let mut rt = runtime();
    let ran = fake_editors(&mut rt);
    let (dir, main, wt) = in_a_worktree(&mut rt);
    let last = || ran.borrow().last().cloned().unwrap();
    // It names the folder, and opens it.
    text_rect(&rt, "fix-login");
    click(&mut rt, "open-editor");
    assert_eq!(last(), format!("code {wt}"));
    // Its menu: the main project (where it started, so listed once) and
    // the files changed.
    click(&mut rt, "editor-more");
    assert!(rt.find("menu-editor-cwd").is_none());
    click(&mut rt, "menu-editor-main");
    assert_eq!(last(), format!("code {main}"));
    assert!(rt.state.thread_menu.is_none());
    click(&mut rt, "editor-more");
    click(&mut rt, "menu-editor-other-0");
    assert_eq!(last(), format!("code {}", dir.display()));
    click(&mut rt, "editor-more");
    click(&mut rt, "menu-editor-file-0");
    assert_eq!(last(), format!("code {wt} {wt}/src/a.rs"));
    // A folder that is gone says so instead.
    let n = ran.borrow().len();
    std::fs::remove_dir_all(&dir).unwrap();
    click(&mut rt, "open-editor");
    assert_eq!(ran.borrow().len(), n);
    assert!(rt.state.error.as_deref().unwrap().contains("isn't there"));
}

#[test]
fn a_project_opens_in_the_app_picked_for_it() {
    let mut rt = runtime();
    let ran = fake_editors(&mut rt);
    let (dir, main, wt) = in_a_worktree(&mut rt);
    let config = dir.join("config");
    let c = config.clone();
    rt.update(move |s, _| s.editors.load(c));
    let last = || ran.borrow().last().cloned().unwrap();
    let pick = |rt: &mut Runtime<State>, app: &str| {
        click(rt, "editor-more");
        click(rt, &format!("menu-open-with-{app}"));
        assert!(rt.state.thread_menu.is_none());
    };
    // Picking an app opens the folder in it, and is what a click does next.
    pick(&mut rt, "kate");
    assert_eq!(last(), format!("kate {wt}"));
    click(&mut rt, "open-editor");
    assert_eq!(last(), format!("kate {wt}"));
    pick(&mut rt, "files");
    let in_files = |p: &str| last() == p || last().ends_with(&format!(" {p}"));
    assert!(in_files(&wt) && !last().starts_with("kate"));
    // Its main project is the same project; another folder isn't.
    click(&mut rt, "editor-more");
    click(&mut rt, "menu-editor-main");
    assert!(in_files(&main) && !last().starts_with("code"));
    click(&mut rt, "editor-more");
    click(&mut rt, "menu-editor-other-0");
    assert_eq!(last(), format!("code {}", dir.display()));
    // Its files still open in the code editor.
    click(&mut rt, "editor-more");
    click(&mut rt, "menu-editor-file-0");
    assert_eq!(last(), format!("code {wt} {wt}/src/a.rs"));
    // The next window knows.
    let mut next = burrow_ui::editor::Editors::with(&|b| b == "code", None);
    assert_eq!(next.app(&main), "vscode");
    next.load(config);
    assert_eq!(next.app(&main), "files");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn files_in_the_conversation_open_at_their_line() {
    use burrow_protocol::{MessageKind, Role, ServerEvent};
    let mut rt = runtime();
    let ran = fake_editors(&mut rt);
    let (dir, main, wt) = in_a_worktree(&mut rt);
    let file = format!("{wt}/src/a.rs");
    let mut call = demo::messages()[1].clone();
    call.uuid = "m-edit".into();
    call.markdown = format!("Edit: {file}");
    call.kind = MessageKind::ToolUse {
        tool_use_id: "tu-1".into(),
        name: "Edit".into(),
        detail: None,
        files: vec![file.clone()],
        line: None,
    };
    let mut result = call.clone();
    result.uuid = "m-edited".into();
    result.role = Role::User;
    result.kind = MessageKind::ToolResult {
        tool_use_id: "tu-1".into(),
        is_error: false,
        line: Some(42),
    };
    let mut msgs = demo::messages();
    msgs.extend([call, result]);
    server(
        &mut rt,
        ServerEvent::Transcript {
            thread: "root".into(),
            messages: msgs,
        },
    );
    click(&mut rt, "activity-m-edit");
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "file-m-edit-0-0");
    let last = || ran.borrow().last().cloned().unwrap();
    assert_eq!(last(), format!("code {wt} --goto {file}:42"));
    // A link in a reply: looked for where the agent works, then where it
    // started; a picture goes to its own app.
    let link = |rt: &mut Runtime<State>, url: &str| {
        let url = url.to_string();
        rt.update(move |s, tx| s.open_link(Some("root"), &url, tx));
    };
    link(&mut rt, "src/a.rs#L7");
    assert_eq!(last(), format!("code {wt} --goto {file}:7"));
    link(&mut rt, "shot.png");
    assert!(last().ends_with(&format!(" {main}/shot.png")) && !last().starts_with("code"));
    // A web page goes to the browser, unless a line of it is pointed at.
    link(&mut rt, "page.html");
    assert!(last().ends_with(&format!(" {wt}/page.html")) && !last().starts_with("code"));
    link(&mut rt, "page.html:3");
    assert_eq!(last(), format!("code {wt} --goto {wt}/page.html:3"));
    // In a window on another machine, over SSH.
    rt.update(|s, _| s.remote = Some(burrow_ui::hosts::demo()));
    let host = rt.state.remote.as_ref().unwrap().host.clone();
    link(&mut rt, "src/a.rs:7");
    assert_eq!(
        last(),
        format!("code --remote ssh-remote+{host} {wt}/ --goto {file}:7")
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn settings_offer_the_editors_installed() {
    let mut rt = runtime_sized((1280.0, 4000.0));
    rt.update(|s, _| s.overlay = Some(burrow_ui::Overlay::Settings));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("set-editor-vscode").is_none(), "none known");
    fake_editors(&mut rt);
    assert!(rt.find("set-editor-vscode").is_some());
    assert!(rt.find("set-editor-kate").is_some());
    assert!(rt.find("set-editor-zed").is_none());
}

/// A subagent in the tasks panel opens its trace in place of the
/// conversation, read again as its task changes; the strip leads back.
#[test]
fn a_subagents_trace_opens_from_the_tasks_panel() {
    let mut rt = runtime();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::TASK_TRACE.into());
        edit_thread(s, "root", |t| t.tasks = demo::tasks(now));
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    rt.update(|s, _| s.outbox.clear());
    click(&mut rt, "task-a1");
    assert_eq!(
        sent(&rt),
        vec![ClientMsg::ReadTrace {
            thread: "root".into(),
            task: "a1".into(),
            from: 0,
        }]
    );
    assert!(rt.find("trace-strip").is_some());
    let mut trace = demo::messages();
    trace.truncate(2);
    trace[0].markdown = "Map the storage layer.".into();
    reply(
        &mut rt,
        ServerEvent::Trace {
            thread: "root".into(),
            task: "a1".into(),
            from: 0,
            messages: trace.clone(),
        },
    );
    let _ = text_rect(&rt, "Map the storage layer.");
    assert_eq!(
        rt.state.model.trace("root", "a1").unwrap().messages().len(),
        2
    );

    // Its task changes: what it added is read, from its last message.
    rt.update(|s, _| {
        s.outbox.clear();
        edit_thread(s, "root", |t| {
            let a = t.tasks.iter_mut().find(|x| x.id == "a1").unwrap();
            a.tool_uses += 1;
        });
    });
    rt.update(|s, tx| {
        let t = s.model.thread("root").unwrap().clone();
        s.apply(
            &burrow_protocol::ServerMsg {
                seq: 2,
                event: ServerEvent::ThreadUpdated { thread: t },
            },
            tx,
        );
    });
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::ReadTrace {
            thread: "root".into(),
            task: "a1".into(),
            from: 1,
        })
    );

    // Back to the conversation; the trace is let go.
    click(&mut rt, "trace-back");
    assert!(rt.find("trace-strip").is_none());
    assert!(rt.state.trace.is_none());
    assert!(rt.state.model.trace("root", "a1").is_none());
}

/// A running task has a stop button where the agent can stop one task
/// alone; a workflow's running agent opens its own trace.
#[test]
fn a_task_stops_and_a_workflow_agent_opens_its_trace() {
    let mut rt = runtime();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::TASK_TRACE.into());
        edit_thread(s, "root", |t| t.tasks = demo::tasks(now));
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("task-stop-b1").is_none(), "daemon can't stop tasks");
    rt.update(|s, _| {
        s.model
            .features
            .push(burrow_protocol::features::STOP_TASK.into());
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("task-stop-b1").is_some());
    assert!(rt.find("task-stop-w1").is_some());
    assert!(rt.find("task-stop-a1").is_none(), "a1 is done");
    rt.update(|s, _| s.outbox.clear());
    click(&mut rt, "task-stop-b1");
    assert_eq!(
        sent(&rt),
        vec![ClientMsg::StopTask {
            thread: "root".into(),
            task: "b1".into(),
        }]
    );

    // On a subagent's card the button stops it, and opens no trace.
    rt.update(|s, _| {
        s.outbox.clear();
        edit_thread(s, "root", |t| {
            let a = t.tasks.iter_mut().find(|x| x.id == "a1").unwrap();
            a.status = burrow_protocol::TaskStatus::Running;
            a.ended_at = None;
        });
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "task-stop-a1");
    assert_eq!(
        sent(&rt),
        vec![ClientMsg::StopTask {
            thread: "root".into(),
            task: "a1".into(),
        }]
    );
    assert!(rt.state.trace.is_none());

    rt.update(|s, _| s.outbox.clear());
    click(&mut rt, "task-agent-w1/verify:fork");
    assert_eq!(
        sent(&rt),
        vec![ClientMsg::ReadTrace {
            thread: "root".into(),
            task: "w1/verify:fork".into(),
            from: 0,
        }]
    );
    assert!(rt.state.trace_task.as_ref().is_some_and(|t| t.id == "w1"));
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    let _ = text_rect(&rt, "verify:fork");
    assert!(rt.find("trace-strip").is_some());

    // An agent that can't stop one task has no stop button.
    rt.update(|s, _| {
        s.close_trace();
        edit_thread(s, "root", |t| t.backend = "copilot".into());
    });
    for _ in 0..3 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("task-stop-b1").is_none());
}

/// With work and hobby on (docs/PROFILES.md), a session's and a topic's
/// menu move them to the other side: to work from a hobby window, to hobby
/// from a work one.
#[test]
fn sessions_and_topics_move_to_the_other_side() {
    let mut rt = runtime();
    // Off: no such items.
    right_click(&mut rt, "tree-root");
    assert!(rt.find("menu-move-side").is_none());
    rt.update(|s, _| {
        s.thread_menu = None;
        s.model
            .features
            .push(burrow_protocol::features::PROFILES.into());
    });
    rt.frame(1.0 / 60.0);
    right_click(&mut rt, "tree-root");
    click(&mut rt, "menu-move-side");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetWork {
            thread: "root".into(),
            work: true
        })
    );
    // The daemon tells this window it left.
    server(
        &mut rt,
        burrow_protocol::ServerEvent::ThreadsRemoved {
            threads: vec!["root".into()],
        },
    );
    assert!(rt.find("tree-root").is_none());

    // A topic, from its menu.
    rt.update(|s, _| {
        s.thread_menu = Some(burrow_ui::ThreadMenu {
            thread: "garden".into(),
            at: (300.0, 300.0),
            kind: burrow_ui::MenuKind::Topic,
        })
    });
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "menu-topic-move-side");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetTopicWork {
            topic: "garden".into(),
            work: true
        })
    );

    // A work window moves to hobby.
    let mut rt = runtime();
    rt.update(|s, _| {
        for f in [
            burrow_protocol::features::PROFILES,
            burrow_protocol::features::WORK_WINDOW,
        ] {
            s.model.features.push(f.into());
        }
    });
    rt.frame(1.0 / 60.0);
    right_click(&mut rt, "tree-root");
    click(&mut rt, "menu-move-side");
    assert_eq!(
        sent(&rt).last(),
        Some(&ClientMsg::SetWork {
            thread: "root".into(),
            work: false
        })
    );
}

/// The agent pill of a thread's composer: another agent picked there gets
/// the full model/effort/permissions picker and sends the next message with
/// the conversation so far (`ContinueOn`) without mutating the old thread.
#[test]
fn the_next_message_can_go_to_another_agent() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    open(&mut rt, "root");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("backend").is_none(), "nothing to switch to");
    rt.update(|s, _| {
        for f in [
            burrow_protocol::features::CODEX,
            burrow_protocol::features::CONTINUE_ON,
        ] {
            s.model.features.push(f.into());
        }
    });
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    pick_agent(&mut rt, "codex");
    assert_eq!(rt.state.switch_target("root"), Some("codex"));
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    // The full model/effort/permissions picker stays available for the new agent.
    assert!(rt.find("model").is_some(), "full picker stays visible");
    let before = rt.state.outbox.len();
    click(&mut rt, "model");
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("model-menu").is_some());
    // Pick a Codex model, effort and permission mode: updates switch_to,
    // does NOT send SetModel/SetEffort/SetPermissionMode to the old thread.
    let codex_model = burrow_client::view::model_groups(&rt.state.model, "codex")[0].1[0]
        .0
        .clone();
    click(&mut rt, &format!("model-{codex_model}"));
    click(&mut rt, "effort-high");
    click(&mut rt, "permission-read-only");
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(
        rt.state.outbox.len(),
        before,
        "editing switch options must not mutate the original thread"
    );
    let sw = rt.state.switch_to.as_ref().unwrap();
    assert_eq!(sw.model.as_deref(), Some(codex_model.as_str()));
    assert_eq!(sw.effort.as_deref(), Some("high"));
    assert_eq!(sw.permission.as_deref(), Some("read-only"));

    rt.update(|s, tx| {
        s.composer = rune::TextEdit::new("Carry on with the tests");
        s.submit(tx);
    });
    let j = rt.state.outbox.last().expect("something sent");
    match serde_json::from_str::<burrow_protocol::ClientEnvelope>(j)
        .unwrap()
        .msg
    {
        ClientMsg::ContinueOn {
            thread,
            backend,
            text,
            model,
            effort,
            permission_mode,
            ultracode,
            ..
        } => {
            assert_eq!(thread, "root");
            assert_eq!(backend, "codex");
            assert_eq!(text, "Carry on with the tests");
            assert_eq!(model.as_deref(), Some(codex_model.as_str()));
            assert_eq!(effort.as_deref(), Some("high"));
            assert_eq!(permission_mode.as_deref(), Some("read-only"));
            assert!(!ultracode);
        }
        other => panic!("{other:?}"),
    }
    assert!(rt.state.switch_to.is_none(), "one message only");
    // Refused: the message and the chosen switch come back.
    let req = last_req(&rt);
    reply(
        &mut rt,
        ServerEvent::Error {
            req: Some(req),
            code: burrow_protocol::ErrorCode::Backend,
            message: "Codex isn't available here".into(),
            thread: None,
        },
    );
    assert_eq!(rt.state.composer.text, "Carry on with the tests");
    assert_eq!(rt.state.switch_target("root"), Some("codex"));

    // Back to its own agent: a plain reply.
    pick_agent(&mut rt, "claude");
    assert!(rt.state.switch_to.is_none());
}

/// While composing a checkpoint or passage branch, the user can pick another
/// agent and its model/effort/permissions (even while the parent is running),
/// sending them on `Checkpoint` / `Fork` while leaving the parent untouched.
#[test]
fn branching_can_switch_agent_and_model() {
    let mut rt = runtime_sized((1280.0, 1000.0));
    open(&mut rt, "root");
    rt.update(|s, _| {
        for f in [
            burrow_protocol::features::CODEX,
            burrow_protocol::features::CONTINUE_ON,
        ] {
            s.model.features.push(f.into());
        }
    });
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }

    // 1. Checkpoint branch onto Codex with explicit model and effort.
    rt.update(|s, tx| s.start_checkpoint(tx));
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        rt.find("backend").is_some(),
        "agent pill stays available while branching"
    );
    pick_agent(&mut rt, "codex");
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    click(&mut rt, "model");
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    let codex_model = burrow_client::view::model_groups(&rt.state.model, "codex")[0].1[0]
        .0
        .clone();
    click(&mut rt, &format!("model-{codex_model}"));
    click(&mut rt, "effort-medium");
    rt.update(|s, tx| {
        s.composer = rune::TextEdit::new("Review this approach");
        s.submit(tx);
    });
    match serde_json::from_str::<burrow_protocol::ClientEnvelope>(rt.state.outbox.last().unwrap())
        .unwrap()
        .msg
    {
        ClientMsg::Checkpoint {
            parent,
            text,
            backend,
            model,
            effort,
            ..
        } => {
            assert_eq!(parent, "root");
            assert_eq!(text, "Review this approach");
            assert_eq!(backend.as_deref(), Some("codex"));
            assert_eq!(model.as_deref(), Some(codex_model.as_str()));
            assert_eq!(effort.as_deref(), Some("medium"));
        }
        other => panic!("{other:?}"),
    }
    assert!(rt.state.switch_to.is_none());

    // 2. Passage branch onto Codex even while the parent is running.
    let mut running = rt.state.model.thread("root").unwrap().clone();
    running.state = burrow_protocol::ThreadState::Running;
    reply(&mut rt, ServerEvent::ThreadUpdated { thread: running });
    rt.update(|s, _| {
        let msg = s
            .model
            .transcript("root")
            .unwrap()
            .messages()
            .iter()
            .find(|m| m.role == burrow_protocol::Role::Assistant)
            .unwrap();
        let end = msg.markdown.len().min(6);
        let quote = msg.markdown[..end].to_string();
        s.branch = Some(burrow_ui::PendingBranch::Passage(
            burrow_client::selection::Selection {
                thread: "root".into(),
                message_uuid: msg.uuid.clone(),
                start: 0,
                end,
                quote,
            },
        ));
    });
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    pick_agent(&mut rt, "codex");
    assert_eq!(
        rt.state.switch_target("root"),
        Some("codex"),
        "branching onto another agent is allowed while parent runs"
    );
    rt.update(|s, tx| {
        s.composer = rune::TextEdit::new("Check this claim");
        s.submit(tx);
    });
    match serde_json::from_str::<burrow_protocol::ClientEnvelope>(rt.state.outbox.last().unwrap())
        .unwrap()
        .msg
    {
        ClientMsg::Fork {
            parent,
            text,
            backend,
            ..
        } => {
            assert_eq!(parent, "root");
            assert_eq!(text, "Check this claim");
            assert_eq!(backend.as_deref(), Some("codex"));
        }
        other => panic!("{other:?}"),
    }

    // 3. Cancelling a branch clears its pending agent switch.
    rt.update(|s, tx| s.start_checkpoint(tx));
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    pick_agent(&mut rt, "codex");
    assert!(rt.state.switch_to.is_some());
    click(&mut rt, "branch-cancel");
    assert!(rt.state.branch.is_none());
    assert!(rt.state.switch_to.is_none());
}
