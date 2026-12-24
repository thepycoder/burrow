//! A made-up navigator state, for tests and screenshots: a goal blocked
//! two levels down, a question for the user, a finished goal of last week.

use std::collections::HashMap;

use burrow_protocol::navigator::{
    NavCandidate, NavChat, NavLogEntry, NavNode, NavigatorState, NodeKind, NodeState,
};

use crate::Feed;
use crate::graph::ThreadInfo;

fn node(
    id: &str,
    parent: Option<&str>,
    title: &str,
    kind: NodeKind,
    state: NodeState,
    threads: &[&str],
    at: i64,
) -> NavNode {
    NavNode {
        id: id.into(),
        parent: parent.map(str::to_string),
        title: title.into(),
        kind,
        state,
        note: None,
        threads: threads.iter().map(|t| t.to_string()).collect(),
        suggest: None,
        order: 0,
        created_at: at,
        updated_at: at,
    }
}

/// The state, as of `now` (Unix ms).
pub fn state(now: i64) -> NavigatorState {
    let h = 3_600_000;
    let mut fix2 = node(
        "fix2",
        Some("rocky"),
        "Try fix 2: the BIOS power setting",
        NodeKind::Step,
        NodeState::Blocked,
        &["rocky-fix"],
        now - 2 * h,
    );
    fix2.note = Some("Fix 1 (new PSU cable) didn't help.".into());
    let mut ssh = node(
        "ssh",
        Some("fix2"),
        "Give the agent SSH access to the Rocky PC",
        NodeKind::Blocker,
        NodeState::Active,
        &["ssh-branch", "ssh-key"],
        now - 10 * 60_000,
    );
    ssh.note = Some("The key is on the laptop; sshd isn't enabled yet.".into());
    let mut verify = node(
        "verify",
        Some("rocky"),
        "Check it boots after a cold start",
        NodeKind::Step,
        NodeState::Open,
        &[],
        now - 2 * h,
    );
    verify.order = 5;
    let mut nav = node(
        "navig",
        Some("track"),
        "Navigator window",
        NodeKind::Step,
        NodeState::Active,
        &["nav-thread"],
        now - 5 * 60_000,
    );
    nav.suggest = Some("The design is settled: back to building it?".into());
    let mut nodes = vec![
        node(
            "rocky",
            None,
            "Rocky PC boots again",
            NodeKind::Goal,
            NodeState::Active,
            &["rocky-root"],
            now - 3 * h,
        ),
        node(
            "cause",
            Some("rocky"),
            "Find the cause",
            NodeKind::Step,
            NodeState::Done,
            &["rocky-root"],
            now - 3 * h,
        ),
        fix2,
        ssh,
        verify,
        node(
            "track",
            None,
            "Stop losing track across threads",
            NodeKind::Goal,
            NodeState::Active,
            &["map-thread"],
            now - h,
        ),
        node(
            "waitrow",
            Some("track"),
            "Waiting-on-you row",
            NodeKind::Step,
            NodeState::Done,
            &["wait-thread"],
            now - 30 * h,
        ),
        node(
            "map",
            Some("track"),
            "Map: spatial memory",
            NodeKind::Step,
            NodeState::Dropped,
            &["map-thread"],
            now - 20 * h,
        ),
        nav,
        node(
            "q",
            Some("track"),
            "Call it the navigator or the organizer?",
            NodeKind::Question,
            NodeState::Waiting,
            &["nav-thread"],
            now - 5 * 60_000,
        ),
        node(
            "desk",
            None,
            "Standing desk moves from the laptop",
            NodeKind::Goal,
            NodeState::Done,
            &["desk-thread"],
            now - 6 * 24 * h,
        ),
        node(
            "desk1",
            Some("desk"),
            "User-ID handshake",
            NodeKind::Note,
            NodeState::Done,
            &["desk-thread"],
            now - 6 * 24 * h,
        ),
    ];
    for (i, n) in nodes.iter_mut().enumerate() {
        n.created_at -= i as i64;
    }
    NavigatorState {
        work: false,
        nodes,
        log: vec![
            NavLogEntry { id: 2, at: now - 4 * 60_000, text: "Filed \u{201c}SSH access\u{201d} under Rocky PC".into(), undone: false },
            NavLogEntry { id: 1, at: now - 50 * 60_000, text: "Renamed \u{201c}hey can you\u{2026}\u{201d} to \u{201c}BIOS power setting\u{201d}".into(), undone: true },
        ],
        scope: vec!["rocky-root".into(), "map-thread".into()],
        candidates: vec![
            NavCandidate { thread: "rocky-root".into(), title: "Rocky PC won't boot".into(), topic: Some("Rocky PC".into()), updated_at: now - h },
            NavCandidate { thread: "map-thread".into(), title: "Rethink the map".into(), topic: Some("Burrow".into()), updated_at: now - 5 * 60_000 },
            NavCandidate { thread: "desk-thread".into(), title: "LINAK desk over BLE".into(), topic: None, updated_at: now - 6 * 24 * h },
        ],
        chat: vec![
            NavChat { from: "user".into(), text: "The SSH thing is for the Rocky PC, not the NAS.".into(), at: now - 6 * 60_000 },
            NavChat { from: "navigator".into(), text: "Moved **Give the agent SSH access** under *Try fix 2*: it blocks the BIOS change. Once sshd runs, fix 2 can go on.".into(), at: now - 5 * 60_000 },
        ],
        busy: false,
        activity: None,
        error: None,
        updated_at: Some(now - 5 * 60_000),
        changed: 3,
        agent: "Claude \u{b7} opus".into(),
    }
}

/// A feed of [`state`] with `focus` open in Burrow.
pub fn feed(now: i64, focus: Option<&str>, dark: Option<bool>) -> Feed {
    let mut threads = HashMap::new();
    for (id, title, parent) in [
        ("rocky-root", "Rocky PC won't boot", None),
        (
            "rocky-fix",
            "\u{201c}the BIOS power setting\u{201d}",
            Some("rocky-root"),
        ),
        (
            "ssh-branch",
            "\u{201c}needs SSH first\u{201d}",
            Some("rocky-fix"),
        ),
        ("ssh-key", "Copy the laptop key", Some("ssh-branch")),
        ("map-thread", "Rethink the map", None),
        ("nav-thread", "Navigator design", Some("map-thread")),
        ("loose", "Something new", None),
    ] {
        threads.insert(
            id.to_string(),
            ThreadInfo {
                title: title.into(),
                parent: parent.map(str::to_string),
            },
        );
    }
    Feed {
        state: Some(state(now)),
        available: true,
        connected: true,
        focus: focus.map(str::to_string),
        dark,
        threads,
        now,
    }
}
