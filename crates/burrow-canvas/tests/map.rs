//! The map in a headless Rune runtime: what it draws at each zoom, and
//! what a click, a right-click, Allow and Ctrl+F ask of the Burrow window.

use std::cell::RefCell;
use std::rc::Rc;

use burrow_canvas::feed::{self, Shade};
use burrow_canvas::layout::Places;
use burrow_canvas::{Action, CARD_KEY, Canvas, SEARCH_KEY};
use burrow_client::Model;
use burrow_protocol::{ClientMsg, ServerEvent, Thread, ThreadGist, Topic};
use rune::{Env, Runtime};

fn thread(id: &str, parent: Option<&str>, topic: Option<&str>, at: i64) -> Thread {
    let mut t: Thread = serde_json::from_value(serde_json::json!({
        "id": id, "backend": "claude", "session_id": id, "cwd": "/w",
        "tree_id": parent.map_or(id.to_string(), |_| "boiler".to_string()),
        "parent_id": parent, "title": format!("{id} title"), "state": "idle",
        "created_at": at, "updated_at": at, "color": "blue",
    }))
    .unwrap();
    t.topic = topic.map(str::to_string);
    t.last_answer_line = Some("ok".into());
    t
}

fn model(now: i64) -> Model {
    let mut branch = thread("valve", Some("boiler"), None, now - 1_000);
    branch.anchor = Some(
        serde_json::from_value(serde_json::json!({
            "parent_id": "boiler", "message_uuid": "m", "start": 0, "end": 3,
            "quote": "the pressure valve", "prefix": "", "suffix": "",
        }))
        .unwrap(),
    );
    branch.title = None;
    let mut waits = thread("pump", None, Some("heat"), now - 500);
    waits.state = burrow_protocol::ThreadState::NeedsInput;
    waits.pending = Some(
        serde_json::from_value(serde_json::json!({
            "id": "req-1", "tool": "Bash", "input": {}, "summary": "Bash: make",
        }))
        .unwrap(),
    );
    let topic = |id: &str, name: &str| Topic {
        id: id.into(),
        name: name.into(),
        created_at: 0,
        named_by: None,
        work: false,
    };
    let mut m = Model::new();
    m.apply_event(&ServerEvent::Snapshot {
        protocol: burrow_protocol::PROTOCOL_VERSION,
        threads: vec![
            thread("boiler", None, Some("heat"), now - 2_000),
            branch,
            waits,
            thread("beans", None, Some("garden"), now - 30 * 86_400_000),
            thread("loose1", None, None, now - 3_000),
        ],
        active: vec![],
        settings: vec![],
        features: vec![],
        topics: vec![topic("heat", "Heat pump"), topic("garden", "Garden")],
        statuses: vec![],
        agent_models: vec![],
        usage: vec![],
    });
    m.apply_event(&ServerEvent::Gists {
        gists: vec![ThreadGist {
            thread: "valve".into(),
            text: "valve, pressure \u{b7} done: replaced".into(),
            written_at: now,
        }],
    });
    m
}

fn now() -> i64 {
    rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

type Asked = Rc<RefCell<Vec<Action>>>;

fn runtime() -> (Runtime<Canvas>, Asked) {
    let now = now();
    let m = model(now);
    let asked: Asked = Rc::default();
    let log = asked.clone();
    let mut c =
        Canvas::new(Places::default()).with_actions(model(now), move |a| log.borrow_mut().push(a));
    c.set_feed(feed::build(&m, Some("boiler"), Some(true), now));
    let mut rt = rune::App::new(burrow_canvas::spec())
        .init(move || c)
        .headless_runtime((1000.0, 700.0), Env::new(true, 1.0));
    for i in 0..4 {
        rt.frame(i as f64 / 60.0);
    }
    (rt, asked)
}

fn settle(rt: &mut Runtime<Canvas>, t: &mut f64) {
    for _ in 0..4 {
        *t += 1.0 / 60.0;
        rt.frame(*t);
    }
}

fn click(rt: &mut Runtime<Canvas>, key: &str, t: &mut f64) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no {key}"));
    rt.pointer_down(x, y);
    *t += 0.02;
    rt.frame(*t);
    rt.pointer_up(x, y);
    settle(rt, t);
}

fn texts(rt: &Runtime<Canvas>) -> Vec<String> {
    rt.elements().into_iter().filter_map(|e| e.text).collect()
}

#[test]
fn the_feed_follows_the_left_bar() {
    let now = now();
    let f = feed::build(&model(now), None, None, now);
    let shades: Vec<_> = f
        .groups
        .iter()
        .map(|g| (g.name.as_str(), g.shade))
        .collect();
    assert_eq!(
        shades,
        [
            ("Heat pump", Shade::Hot),
            ("Garden", Shade::Quiet),
            ("Loose", Shade::Loose)
        ]
    );
}

#[test]
fn far_out_groups_are_names_and_near_cards_say_what_they_are() {
    let (mut rt, _) = runtime();
    let mut t = 0.1;
    // Untouched, it fits everything: far out, names only.
    rt.update(|c, tx| c.zoom_out_fully(tx));
    settle(&mut rt, &mut t);
    assert!(rt.find(&CARD_KEY("boiler")).is_none(), "no cards far out");
    assert!(texts(&rt).iter().any(|s| s == "Heat pump"));
    // Clicking a group's name zooms in on it, where cards say what they are.
    click(&mut rt, "group-heat", &mut t);
    assert!(rt.state.zoom_scale() >= 0.5);
    assert!(rt.find(&CARD_KEY("boiler")).is_some());
    let all = texts(&rt);
    assert!(
        all.iter().any(|s| s.contains("the pressure valve")),
        "{all:?}"
    );
    assert!(
        all.iter()
            .any(|s| s == "valve, pressure \u{b7} done: replaced")
    );
}

#[test]
fn a_card_opens_its_thread_and_answers_its_permission() {
    let (mut rt, asked) = runtime();
    let mut t = 0.1;
    rt.update(|c, tx| c.zoom_to("heat", tx));
    settle(&mut rt, &mut t);
    click(&mut rt, &CARD_KEY("valve"), &mut t);
    click(&mut rt, "allow-pump", &mut t);
    let asked = asked.borrow();
    assert_eq!(asked[0], Action::Open("valve".into()));
    assert!(
        matches!(&asked[1], Action::Send(ClientMsg::AnswerPermission { thread, req_id, allow: true, .. })
            if thread == "pump" && req_id == "req-1"),
        "{:?}",
        asked[1]
    );
}

#[test]
fn a_right_click_files_the_session_under_a_topic() {
    let (mut rt, asked) = runtime();
    let mut t = 0.1;
    rt.update(|c, tx| c.zoom_to(feed::LOOSE, tx));
    settle(&mut rt, &mut t);
    let (x, y) = rt.find(&CARD_KEY("loose1")).expect("the loose card");
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    settle(&mut rt, &mut t);
    click(&mut rt, "move-to-heat", &mut t);
    assert_eq!(
        asked.borrow().last(),
        Some(&Action::Send(ClientMsg::SetTopic {
            thread: "loose1".into(),
            topic: Some("heat".into()),
        }))
    );
}

#[test]
fn ctrl_f_searches_like_the_left_bar_and_enter_opens_the_first() {
    let (mut rt, asked) = runtime();
    let mut t = 0.1;
    rt.key(rune::KeyEvent {
        key: rune::Key::Text("f".into()),
        mods: rune::Mods {
            ctrl: true,
            ..Default::default()
        },
    });
    settle(&mut rt, &mut t);
    assert!(rt.find(SEARCH_KEY).is_some(), "the search field opens");
    rt.paste("beans");
    settle(&mut rt, &mut t);
    assert!(
        texts(&rt).iter().any(|s| s == "1 match"),
        "{:?}",
        texts(&rt)
    );
    rt.key(rune::KeyEvent {
        key: rune::Key::Enter,
        mods: Default::default(),
    });
    settle(&mut rt, &mut t);
    assert_eq!(asked.borrow().last(), Some(&Action::Open("beans".into())));
    assert!(
        rt.find(&CARD_KEY("beans")).is_some(),
        "and the map shows it"
    );
}

#[test]
fn the_last_view_comes_back() {
    let now = now();
    let m = model(now);
    let f = feed::build(&m, None, Some(true), now);
    let mut places = Places::default();
    places.assign(&f);
    places.camera = Some(burrow_canvas::layout::Camera {
        scale: 0.8,
        center: [0.0, 0.0],
    });
    let mut c = Canvas::new(places);
    c.set_feed(f);
    let mut rt = rune::App::new(burrow_canvas::spec())
        .init(move || c)
        .headless_runtime((1000.0, 700.0), Env::new(true, 1.0));
    let mut t = 0.0;
    settle(&mut rt, &mut t);
    assert!(
        (rt.state.zoom_scale() - 0.8).abs() < 0.01,
        "{}",
        rt.state.zoom_scale()
    );
}
