//! Headless Rune runtime tests (no GPU, no window): the demo tree renders,
//! and a real drag-selection travels through Rune's selection events, the
//! source locator and the overlap check into a Fork request.

use burrow_protocol::ClientMsg;
use burrow_ui::{State, demo, view};
use rune::{Env, Runtime};

fn runtime() -> Runtime<State> {
    let mut s = State::default();
    demo::load(&mut s);
    let mut rt = Runtime::new(
        s,
        view,
        (1280.0, 800.0),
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
