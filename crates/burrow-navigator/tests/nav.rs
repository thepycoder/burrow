//! The navigator window in a headless Rune runtime: what a click on a node,
//! Place, Update and Enter in the box ask of Burrow.

use std::cell::RefCell;
use std::rc::Rc;

use burrow_navigator::{Action, INPUT_KEY, NODE_KEY, Navigator, sample};
use burrow_protocol::ClientMsg;
use burrow_protocol::navigator::{NavRequest, NodeState};
use rune::{Env, Runtime};

type Asked = Rc<RefCell<Vec<Action>>>;

fn now() -> i64 {
    rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn runtime(
    focus: Option<&str>,
    edit: impl FnOnce(&mut burrow_navigator::Feed),
) -> (Runtime<Navigator>, Asked, f64) {
    let asked: Asked = Rc::default();
    let log = asked.clone();
    let mut feed = sample::feed(now(), focus, Some(true));
    edit(&mut feed);
    let mut n = Navigator::with_actions(move |a| log.borrow_mut().push(a));
    n.set_feed(feed);
    let mut rt = rune::App::new(burrow_navigator::spec())
        .init(move || n)
        .headless_runtime((560.0, 900.0), Env::new(true, 1.0));
    let mut t = 0.0;
    settle(&mut rt, &mut t);
    (rt, asked, t)
}

fn settle(rt: &mut Runtime<Navigator>, t: &mut f64) {
    for _ in 0..4 {
        *t += 1.0 / 60.0;
        rt.frame(*t);
    }
}

fn click(rt: &mut Runtime<Navigator>, key: &str, t: &mut f64) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no {key}"));
    rt.pointer_down(x, y);
    *t += 0.02;
    rt.frame(*t);
    rt.pointer_up(x, y);
    settle(rt, t);
}

fn texts(rt: &Runtime<Navigator>) -> Vec<String> {
    rt.elements().into_iter().filter_map(|e| e.text).collect()
}

fn requests(asked: &Asked) -> Vec<NavRequest> {
    asked
        .borrow()
        .iter()
        .filter_map(|a| match a {
            Action::Send(ClientMsg::Navigator { request }) => Some(request.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_branch_shows_where_it_fits_and_a_node_opens_its_thread() {
    // The focused thread is two branches below the blocker's own threads.
    let (mut rt, asked, mut t) = runtime(Some("ssh-key"), |_| {});
    let all = texts(&rt);
    assert!(all.iter().any(|s| s == "you are here"), "{all:?}");
    assert!(rt.find("crumb-rocky").is_some() && rt.find("crumb-ssh").is_some());
    // The finished goal of last week is folded away under Dormant.
    assert!(rt.find(&NODE_KEY("desk")).is_none());
    click(&mut rt, "nav-dormant", &mut t);
    assert!(rt.find(&NODE_KEY("desk")).is_some());
    click(&mut rt, &NODE_KEY("cause"), &mut t);
    assert_eq!(
        asked.borrow().last(),
        Some(&Action::Open("rocky-root".into()))
    );
}

#[test]
fn an_unplaced_thread_can_be_placed() {
    let (mut rt, asked, mut t) = runtime(Some("loose"), |_| {});
    assert!(texts(&rt).iter().any(|s| s == "Not placed yet"));
    click(&mut rt, "nav-place", &mut t);
    assert_eq!(
        requests(&asked),
        [NavRequest::Place {
            thread: "loose".into()
        }]
    );
}

#[test]
fn update_and_talking_to_it() {
    let (mut rt, asked, mut t) = runtime(None, |_| {});
    assert!(texts(&rt).iter().any(|s| s == "Update (3)"));
    click(&mut rt, "nav-update", &mut t);
    click(&mut rt, INPUT_KEY, &mut t);
    rt.paste("The SSH key is for the NAS");
    settle(&mut rt, &mut t);
    rt.key(rune::KeyEvent {
        key: rune::Key::Enter,
        mods: Default::default(),
    });
    settle(&mut rt, &mut t);
    assert_eq!(
        requests(&asked),
        [
            NavRequest::Update,
            NavRequest::Say {
                text: "The SSH key is for the NAS".into()
            }
        ]
    );
    assert!(rt.state.input_text().is_empty(), "the box empties");
}

#[test]
fn a_solved_blocker_loses_its_label() {
    let labels = |ssh: NodeState| {
        let (rt, _, _) = runtime(None, |f| {
            let nodes = &mut f.state.as_mut().unwrap().nodes;
            nodes.iter_mut().find(|n| n.id == "ssh").unwrap().state = ssh;
        });
        // The PSU cable, a blocker that is done, shows either way.
        assert!(rt.find(&NODE_KEY("cable")).is_some());
        texts(&rt).iter().filter(|s| *s == "BLOCKER").count()
    };
    assert_eq!(labels(NodeState::Active), 1);
    assert_eq!(labels(NodeState::Done), 0);
}

#[test]
fn undo_a_change() {
    let (mut rt, asked, mut t) = runtime(None, |_| {});
    click(&mut rt, "nav-log", &mut t);
    // Entry 1 is undone already: only entry 2 has Undo.
    assert!(rt.find("undo-1").is_none());
    click(&mut rt, "undo-2", &mut t);
    assert_eq!(requests(&asked), [NavRequest::Undo { entry: 2 }]);
}

#[test]
fn collapse_all_and_expand_all() {
    let (mut rt, _, mut t) = runtime(Some("ssh-key"), |_| {});
    assert!(rt.find(&NODE_KEY("cause")).is_some(), "children start open");
    assert!(texts(&rt).iter().any(|s| s == "Collapse all"));

    click(&mut rt, "nav-collapse-all", &mut t);
    assert!(rt.find(&NODE_KEY("cause")).is_none(), "children collapsed");
    assert!(rt.find(&NODE_KEY("ssh")).is_none(), "nested children collapsed");
    assert!(texts(&rt).iter().any(|s| s == "Expand all"));

    click(&mut rt, "nav-collapse-all", &mut t);
    assert!(rt.find(&NODE_KEY("cause")).is_some(), "children expanded again");
    assert!(rt.find(&NODE_KEY("ssh")).is_some(), "nested children expanded again");
    assert!(texts(&rt).iter().any(|s| s == "Collapse all"));
}
