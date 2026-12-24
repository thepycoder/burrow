//! What the map shows, drawn from the main window's [`Model`] by the same
//! rules as its left bar ([`view::topics`]): the topics, the hot ones first,
//! their trees and every branch. Plain data, so it crosses to the map's
//! window as it is.

use burrow_client::Model;
use burrow_client::view::{self, TopicKind, TreeNode};
use burrow_protocol::{ThreadId, ThreadState};

/// How bright a group draws: as current as the left bar has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shade {
    /// One of the topics the user is in these days.
    Hot,
    Earlier,
    /// Nothing happened in it for two weeks.
    Quiet,
    /// The sessions under no topic.
    Loose,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Feed {
    /// Topics in the left bar's order, then the loose sessions.
    pub groups: Vec<Group>,
    /// The thread the Burrow window has open.
    pub focus: Option<ThreadId>,
    /// The theme: dark, light, or `None` to follow the system.
    pub dark: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// The topic's id, or [`LOOSE`].
    pub key: String,
    pub name: String,
    pub shade: Shade,
    /// Newest activity in it (Unix milliseconds).
    pub latest: i64,
    pub running: bool,
    pub needs_input: bool,
    pub unread: usize,
    /// A few words a line: the gists of its liveliest threads (open before
    /// done, newest first), at most [`BRIEF`].
    pub brief: Vec<String>,
    /// Most recently active first.
    pub trees: Vec<Node>,
}

/// The most lines in a group's brief.
pub const BRIEF: usize = 3;

/// The key of the loose sessions' group.
pub const LOOSE: &str = "loose";

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub id: ThreadId,
    /// A root's title; a branch's name, when it has one.
    pub title: String,
    /// A branch's passage it was forked from.
    pub quote: Option<String>,
    pub gist: Option<String>,
    pub state: ThreadState,
    pub unread: bool,
    pub pinned: bool,
    /// Its colour's palette key, once it has one.
    pub color: Option<String>,
    /// A permission it waits on, which the card answers: (request, what).
    pub permission: Option<(String, String)>,
    pub latest: i64,
    /// When the thread was made (Unix milliseconds).
    pub created: i64,
    pub children: Vec<Node>,
}

impl Node {
    /// It and every branch below it.
    pub fn count(&self) -> usize {
        1 + self.children.iter().map(Node::count).sum::<usize>()
    }

    /// It or a branch below it is running or waits on the user.
    pub fn active(&self) -> bool {
        matches!(self.state, ThreadState::Running | ThreadState::NeedsInput)
            || self.children.iter().any(Node::active)
    }

    pub fn walk<'a>(&'a self, out: &mut Vec<&'a Node>) {
        out.push(self);
        for c in &self.children {
            c.walk(out);
        }
    }
}

/// What the map shows of `model` at `now` (Unix milliseconds).
pub fn build(model: &Model, focus: Option<&str>, dark: Option<bool>, now: i64) -> Feed {
    let mut groups = Vec::new();
    for g in view::topics(model, now) {
        let (key, shade) = match &g.kind {
            TopicKind::Topic(id) => (
                id.clone(),
                if g.hot {
                    Shade::Hot
                } else if g.quiet {
                    Shade::Quiet
                } else {
                    Shade::Earlier
                },
            ),
            TopicKind::Loose => (LOOSE.to_string(), Shade::Loose),
            // Started in another app and not continued here: hidden, as
            // folded away in the left bar.
            TopicKind::Imported => continue,
        };
        let trees: Vec<Node> = g.trees.iter().filter_map(|t| node(model, t)).collect();
        let brief = brief(&trees);
        if trees.is_empty() && !matches!(g.kind, TopicKind::Topic(_)) {
            continue;
        }
        groups.push(Group {
            key,
            name: g.name.clone(),
            shade,
            latest: g.latest,
            running: g.any_running,
            needs_input: g.any_needs_input,
            unread: g.unread,
            brief,
            trees,
        });
    }
    Feed {
        groups,
        focus: focus.map(str::to_string),
        dark,
    }
}

/// The gists of a group's threads that say the most now: waiting or open
/// before done, newest first.
fn brief(trees: &[Node]) -> Vec<String> {
    let mut all = Vec::new();
    for t in trees {
        t.walk(&mut all);
    }
    let mut with: Vec<(&Node, &str)> = all
        .into_iter()
        .filter_map(|n| Some((n, n.gist.as_deref()?.trim())))
        .filter(|(_, g)| !g.is_empty())
        .collect();
    let done = |g: &str| g.rsplit('·').next().unwrap_or(g).trim_start().starts_with("done");
    with.sort_by_key(|(n, g)| (n.state != ThreadState::NeedsInput, done(g), -n.latest));
    let mut out: Vec<String> = Vec::new();
    for (_, g) in with {
        if !out.iter().any(|o| o == g) {
            out.push(g.to_string());
        }
        if out.len() == BRIEF {
            break;
        }
    }
    out
}

/// A thread shows once it has had an answer (or waits on the user), so
/// there's something to say about it.
fn shows(t: &burrow_protocol::Thread) -> bool {
    t.last_answer_line.is_some() || t.state == ThreadState::NeedsInput
}

fn node(model: &Model, n: &TreeNode) -> Option<Node> {
    let t = n.thread;
    let children: Vec<Node> = n.children.iter().filter_map(|c| node(model, c)).collect();
    if !shows(t) && children.is_empty() {
        return None;
    }
    let quote = t
        .anchor
        .as_ref()
        .filter(|a| !a.checkpoint && !a.quote.trim().is_empty())
        .map(|a| a.quote.split_whitespace().collect::<Vec<_>>().join(" "));
    let title = match (&quote, &t.title) {
        // A branch is known by its passage; a name it was given comes after.
        (Some(_), Some(title)) if !t.title_source.is_derived() => title.clone(),
        (Some(_), _) => String::new(),
        _ => view::label(t, 12),
    };
    let permission = t
        .pending
        .as_ref()
        .filter(|p| !p.is_question && t.state == ThreadState::NeedsInput)
        .map(|p| (p.id.clone(), p.summary.clone()));
    Some(Node {
        id: t.id.clone(),
        title,
        quote,
        gist: model.gists.get(&t.id).cloned(),
        state: t.state,
        unread: t.is_done_unread(),
        pinned: t.todo,
        color: t.color.clone(),
        permission,
        latest: n.latest,
        created: t.created_at,
        children,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use burrow_protocol::{ServerEvent, Thread, ThreadGist, Topic};

    pub(crate) fn thread(id: &str, parent: Option<&str>, topic: Option<&str>, at: i64) -> Thread {
        let mut t: Thread = serde_json::from_value(serde_json::json!({
            "id": id, "backend": "claude", "session_id": id, "cwd": "/w",
            "tree_id": parent.map_or(id.to_string(), |_| "r".to_string()),
            "parent_id": parent, "title": format!("Title {id}"), "state": "idle",
            "created_at": at, "updated_at": at,
        }))
        .unwrap();
        t.topic = topic.map(str::to_string);
        t.last_answer_line = Some("ok".into());
        t
    }

    #[test]
    fn follows_the_left_bar_and_hides_what_has_nothing_to_say() {
        let mut m = Model::new();
        let mut silent = thread("silent", None, Some("g"), 5);
        silent.last_answer_line = None;
        let mut branch = thread("b", Some("r"), None, 4);
        branch.anchor = Some(
            serde_json::from_value(serde_json::json!({
                "parent_id": "r", "message_uuid": "m", "start": 0, "end": 3,
                "quote": "the  valve", "prefix": "", "suffix": "",
            }))
            .unwrap(),
        );
        m.apply_event(&ServerEvent::Snapshot {
            protocol: burrow_protocol::PROTOCOL_VERSION,
            threads: vec![
                thread("r", None, Some("g"), 3),
                branch,
                silent,
                thread("l", None, None, 1),
            ],
            active: vec![],
            settings: vec![],
            features: vec![],
            topics: vec![Topic {
                id: "g".into(),
                name: "Garden".into(),
                created_at: 0,
                named_by: None,
                work: false,
            }],
            statuses: vec![],
            agent_models: vec![],
            usage: vec![],
        });
        m.apply_event(&ServerEvent::Gists {
            gists: vec![ThreadGist {
                thread: "b".into(),
                text: "valve · done: fixed".into(),
                written_at: 1,
            }],
        });
        let f = build(&m, Some("b"), Some(true), 10);
        assert_eq!(f.groups.len(), 2);
        let g = &f.groups[0];
        assert_eq!((g.name.as_str(), g.shade), ("Garden", Shade::Hot));
        assert_eq!(g.trees.len(), 1, "the silent session isn't drawn");
        let b = &g.trees[0].children[0];
        assert_eq!(b.quote.as_deref(), Some("the valve"));
        assert_eq!(b.gist.as_deref(), Some("valve · done: fixed"));
        assert_eq!(f.groups[1].key, LOOSE);
        assert_eq!(f.focus.as_deref(), Some("b"));
    }
}
