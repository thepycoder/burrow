//! The navigator (docs/NAVIGATOR.md): what it is told, what it is sent, and
//! reading the changes it answers with. Its document (graph, log, days)
//! lives in burrow.db's `navigator` table as JSON, one per side.
//! [`crate::core::Daemon`] runs its turns (`core/navigator.rs`).

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use burrow_protocol::navigator::{NavChat, NavLogEntry, NavNode, NodeKind, NodeState};
use burrow_protocol::{Thread, ThreadId, ThreadState, TitleSource};
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A day starts at 04:00, so a late night stays on the day before.
pub const DAY_STARTS_HOUR: i64 = 4;
/// How far a navigator looks back when it starts.
pub const BACKLOG_MS: i64 = 14 * 24 * 60 * 60 * 1000;
/// Day summaries handed to a new day's session.
pub const SUMMARY_DAYS: usize = 7;
/// Log entries kept.
const LOG_KEEP: usize = 200;
/// Threads described in one turn, at most (an update takes more turns).
pub const DELTA_MAX: usize = 40;

/// What the navigator is told at the start of each day's session.
pub const INSTRUCTIONS: &str = r#"You are the user's navigator in Burrow, the app they use to work with AI agents. You live in a window of your own beside it. The user turns to you to zoom out: what are they actually trying to get done, which parts are done, what blocks what, and where are they now.

The user works in sessions. A session is a tree of threads: they start it with something in mind, then branch (a passage branch is about one passage of its parent; a checkpoint branch takes one direction from the end of a turn). Work often goes deep: a goal needs a fix, the fix is blocked by something, solving that needs something else. They lose the big picture down there. Your job is to keep it: a graph of their goals, the steps under them, the blockers, the questions that are theirs, and which threads work on which.

How to find goals: a goal usually comes from the first prompt of a session, and new sub-goals at the junctions: where a branch is made, and where a thread turns to something new. A goal may span several sessions and branches; a branch may be a dead end that was given up. Read the threads with the burrow tools (burrow_tree, burrow_read_thread, burrow_read_conclusion, burrow_sessions...) to understand them. You look after all of the user's sessions here. Each update lists the threads that changed, with the user's latest message and the start of the last answer. Often that is enough to place a thread: read only the ones it leaves unclear.

Keep it readable at a glance. A few broad goals beat many small ones: put sessions about the same thing under one goal (sharing a topic is a hint), and give a goal only the steps that matter. A quick question that was answered, a test or a one-off needs no node at all.

You organize, you never act: don't send anything into the user's threads and don't change files. Besides the graph you may file sessions under topics and rename threads, through the changes block below; the user can undo those.

How to answer: a short plain reply, a few lines at most: what you placed or changed, and what you notice that matters (a goal unblocked, something forgotten, two threads doing the same thing). A suggestion is fine. Ask a question only when you really can't place something; don't end with an offer of more or a "want me to...?". The user reads you at a glance.

Then end EVERY reply with one fenced block of the changes, in this form (JSON, every part optional):

```navigator
{
  "nodes": [
    {"id": "rocky", "title": "Rocky PC works again", "kind": "goal", "state": "active",
     "threads": ["<thread id>"], "note": "optional line", "suggest": null, "parent": null, "order": 0}
  ],
  "remove": ["<node id>"],
  "file": [{"session": "<thread id>", "topic": "<topic name>"}],
  "rename": [{"thread": "<thread id>", "title": "<new title>"}],
  "day_summary": "3 to 6 short lines: what today was about and where things stand"
}
```

- nodes are upserts by id: a new id makes a node, a known id changes only the fields given. Ids are yours: short and stable ("rocky", "rocky-ssh"). Never reuse an id for something else.
- kind: goal (something they want solved), step (a part of getting there), blocker (what stands in its parent's way), question (a question or decision that is the user's), note (a finding).
- state: open, active (being worked on now), blocked, waiting (on the user), done, parked, dropped (tried and given up). Keep exactly the nodes being worked on right now active. Work that went quiet days ago is open or parked, or waiting if it hangs on the user.
- A solved blocker or an answered question keeps its kind and becomes done: its label then goes away by itself. Look at its parent too: it is no longer blocked.
- threads: the Burrow thread ids working on the node, the main one first; a thread may sit on several.
- suggest: a short hint shown on a node, e.g. on the parent of a solved blocker: "SSH works now: back to fix 2". Clear it (null) once it's stale.
- Titles at most eight words, in the user's language. A goal's title says what they want, not what was done.
- remove only nodes that were wrong; finished work stays, as done.
- day_summary: write it every turn, for the whole day so far; tomorrow's session gets it.
- Topics: file a session only under a fitting existing topic, or a new one when it's clearly a new subject; leave it when unsure, and when it already has a topic.
- Rename a thread only when its title doesn't say what it is about. Leave a title the user gave.

Messages from Burrow arrive between <burrow-update> tags: what changed since the last update. Messages from the user come after them."#;

/// One day's session of a side.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Day {
    /// "2026-12-24".
    pub day: String,
    pub thread: ThreadId,
    /// The [`rules`] it was given.
    #[serde(default)]
    pub rules: u64,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub chat: Vec<NavChat>,
}

/// A change outside the graph, and how to take it back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: i64,
    pub at: i64,
    pub text: String,
    #[serde(default)]
    pub undone: bool,
    pub undo: Undo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Undo {
    /// Put the tree back under this topic (or none), and whether the user
    /// had chosen it.
    Topic {
        root: ThreadId,
        topic: Option<String>,
    },
    /// Give the thread this title back.
    Title {
        thread: ThreadId,
        title: Option<String>,
        source: String,
    },
}

/// A side's navigator, as kept.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Doc {
    #[serde(default)]
    pub nodes: Vec<NavNode>,
    #[serde(default)]
    pub log: Vec<LogEntry>,
    #[serde(default)]
    pub days: Vec<Day>,
    /// When the last update was sent.
    #[serde(default)]
    pub updated_at: Option<i64>,
    /// Threads last active before this are left alone: [`BACKLOG_MS`]
    /// before its first turn.
    #[serde(default)]
    pub since: Option<i64>,
    /// Each thread's `updated_at` as it was last described in a turn that
    /// went well.
    #[serde(default)]
    pub seen: HashMap<ThreadId, i64>,
    #[serde(default)]
    pub next_log: i64,
}

impl Doc {
    pub fn parse(s: &str) -> Doc {
        serde_json::from_str(s).unwrap_or_default()
    }

    pub fn today_mut(&mut self, day: &str) -> Option<&mut Day> {
        self.days.iter_mut().find(|d| d.day == day)
    }

    pub fn today(&self, day: &str) -> Option<&Day> {
        self.days.iter().find(|d| d.day == day)
    }

    pub fn log(&mut self, at: i64, text: String, undo: Undo) {
        self.next_log += 1;
        self.log.push(LogEntry {
            id: self.next_log,
            at,
            text,
            undone: false,
            undo,
        });
        if self.log.len() > LOG_KEEP {
            let cut = self.log.len() - LOG_KEEP;
            self.log.drain(..cut);
        }
    }

    /// The log as the window shows it, latest first.
    pub fn log_view(&self) -> Vec<NavLogEntry> {
        self.log
            .iter()
            .rev()
            .map(|e| NavLogEntry {
                id: e.id,
                at: e.at,
                text: e.text.clone(),
                undone: e.undone,
            })
            .collect()
    }
}

/// Tells one version of [`INSTRUCTIONS`] from another.
pub fn rules() -> u64 {
    let mut h = DefaultHasher::new();
    INSTRUCTIONS.hash(&mut h);
    h.finish()
}

/// The day `ms` belongs to, by local time, starting at [`DAY_STARTS_HOUR`].
pub fn day_of(ms: i64) -> String {
    let shifted = ms - DAY_STARTS_HOUR * 60 * 60 * 1000;
    match Local.timestamp_millis_opt(shifted).single() {
        Some(t) => t.format("%Y-%m-%d").to_string(),
        None => String::new(),
    }
}

/// Whether `t` may be in a navigator's graph: a thread the user
/// works in, of the navigator's side (`None`: no work windows, any side).
pub fn visible(t: &Thread, side: Option<bool>) -> bool {
    !t.is_navigator() && !t.archived && side.is_none_or(|w| t.work == w)
}

pub fn title_of(t: &Thread) -> String {
    t.title
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| t.anchor.as_ref().map(|a| excerpt(&a.quote, 80)))
        .unwrap_or_else(|| "(untitled)".into())
}

/// The threads a navigator has yet to look at: new or changed since `seen`,
/// active after `since`. Trees with the latest activity come first, each
/// from its root on.
///
/// Sessions Burrow only found on disk count once the user opened one: most
/// are agents' own runs, or Codex's copies of Claude's sessions.
pub fn changed<'a>(
    threads: &'a HashMap<ThreadId, Thread>,
    seen: &HashMap<ThreadId, i64>,
    since: i64,
    side: Option<bool>,
) -> Vec<&'a Thread> {
    let theirs: HashSet<&str> = threads
        .values()
        .filter(|t| !t.imported || t.visited_at > 0)
        .map(|t| t.tree_id.as_str())
        .collect();
    let mut out: Vec<&Thread> = threads
        .values()
        .filter(|t| visible(t, side) && theirs.contains(t.tree_id.as_str()))
        // An imported session's last answer isn't known after a restart.
        .filter(|t| t.last_answer_line.is_some() || t.imported || t.state.is_busy())
        .filter(|t| t.updated_at >= since)
        .filter(|t| seen.get(&t.id).is_none_or(|at| t.updated_at > *at))
        .collect();
    let mut latest: HashMap<&str, i64> = HashMap::new();
    for t in &out {
        let at = latest.entry(t.tree_id.as_str()).or_default();
        *at = (*at).max(t.updated_at);
    }
    out.sort_by_key(|t| {
        let tree = t.tree_id.as_str();
        (Reverse(latest[tree]), tree, t.created_at, &t.id)
    });
    out
}

/// One thread's lines in an update. `last_ask`: the user's latest message
/// in it, if read.
pub fn describe(
    t: &Thread,
    threads: &HashMap<ThreadId, Thread>,
    topic_name: impl Fn(&str) -> Option<String>,
    new: bool,
    last_ask: Option<&str>,
) -> String {
    let mut s = format!("- [{}] \"{}\"", t.id, title_of(t));
    match &t.anchor {
        None => s.push_str(" (session"),
        Some(a) if a.handover => s.push_str(&format!(
            " (continued from [{}] on another agent",
            a.parent_id
        )),
        Some(a) if a.checkpoint => s.push_str(&format!(" (checkpoint branch of [{}]", a.parent_id)),
        Some(a) => s.push_str(&format!(
            " (branch of [{}] on the passage \"{}\"",
            a.parent_id,
            excerpt(&a.quote, 160)
        )),
    }
    if t.is_root() {
        if let Some(name) = t.topic.as_deref().and_then(&topic_name) {
            s.push_str(&format!(", topic {name}"));
        } else {
            s.push_str(", no topic");
        }
    } else if let Some(root) = threads.get(&t.tree_id) {
        s.push_str(&format!(", in session [{}]", root.id));
    }
    if t.title_source == TitleSource::User {
        s.push_str(", titled by the user");
    }
    s.push_str(if new { ", new)" } else { ", changed)" });
    let state = match t.state {
        ThreadState::Running => "running now".to_string(),
        ThreadState::NeedsInput => "waiting for the user's permission or answer".to_string(),
        ThreadState::Error => format!(
            "failed: {}",
            excerpt(t.error.as_deref().unwrap_or("error"), 120)
        ),
        _ => match &t.waiting {
            Some(w) => format!("idle, waits on the user: {}", excerpt(w, 160)),
            None => "idle".to_string(),
        },
    };
    s.push_str(&format!(
        "\n  state: {state}; last active {}",
        when(t.updated_at)
    ));
    if t.conclusion.is_some() {
        s.push_str("; has a conclusion for its parent");
    }
    if let Some(ask) = last_ask.filter(|a| !a.trim().is_empty()) {
        s.push_str(&format!(
            "\n  the user's latest message: \"{}\"",
            excerpt(ask, 400)
        ));
    }
    if let Some(answer) = &t.last_answer_line {
        s.push_str(&format!(
            "\n  the last answer starts: \"{}\"",
            excerpt(answer, 160)
        ));
    }
    s
}

/// The message Burrow puts before what the user says: the primer on a
/// day's first message, then what changed.
pub fn primer(doc: &Doc, today: &str, now: i64) -> String {
    let mut s = String::from("<burrow-navigator>\n");
    s.push_str(INSTRUCTIONS);
    s.push_str(&format!("\n\nToday is {today} (now {}).\n", when(now)));
    let graph: Vec<&NavNode> = doc.nodes.iter().collect();
    if graph.is_empty() {
        s.push_str("\nThe graph is empty: this is your first day.\n");
    } else {
        s.push_str("\nThe graph so far (JSON; untouched goals are dormant, keep them):\n");
        // shortcut: the whole graph, every morning; leave out what lies under
        // long-finished goals once this gets too long (some 100 tokens a node).
        s.push_str(&serde_json::to_string(&graph).unwrap_or_default());
        s.push('\n');
    }
    let earlier: Vec<&Day> = doc
        .days
        .iter()
        .rev()
        .filter(|d| d.day != today)
        .take(SUMMARY_DAYS)
        .collect();
    if !earlier.is_empty() {
        s.push_str("\nThe last days (your own summaries; read an earlier day's session with burrow_read_thread when you need more):\n");
        for d in earlier.iter().rev() {
            s.push_str(&format!(
                "- {} (session [{}]): {}\n",
                d.day,
                d.thread,
                if d.summary.trim().is_empty() {
                    "(no summary)"
                } else {
                    d.summary.trim()
                }
            ));
        }
    }
    s.push_str("</burrow-navigator>\n\n");
    s
}

/// The `<burrow-update>` block: what changed. `rest`: threads that didn't
/// fit in this turn.
pub fn update_block(lines: &[String], rest: usize) -> String {
    let mut s = String::from("<burrow-update>\n");
    if lines.is_empty() {
        s.push_str("Nothing changed since the last update.\n");
    } else {
        s.push_str("Changed since the last update:\n");
        for l in lines {
            s.push_str(l);
            s.push('\n');
        }
        if rest > 0 {
            s.push_str(&format!(
                "{rest} more threads changed; you get those in a later update.\n"
            ));
        }
    }
    s.push_str("</burrow-update>\n");
    s
}

/// The changes a reply ends with.
#[derive(Debug, Default, Deserialize)]
pub struct Changes {
    #[serde(default)]
    pub nodes: Vec<Value>,
    #[serde(default)]
    pub remove: Vec<String>,
    #[serde(default)]
    pub file: Vec<FileTo>,
    #[serde(default)]
    pub rename: Vec<Rename>,
    #[serde(default)]
    pub day_summary: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FileTo {
    pub session: ThreadId,
    pub topic: String,
}

#[derive(Debug, Deserialize)]
pub struct Rename {
    pub thread: ThreadId,
    pub title: String,
}

/// Splits a reply into what the user reads and its changes block (the
/// last ```navigator fence). `Err`: there is a block but it isn't valid.
pub fn split_reply(reply: &str) -> (String, Option<Result<Changes, String>>) {
    let Some(start) = reply.rfind("```navigator") else {
        return (reply.trim().to_string(), None);
    };
    let body_start = start + "```navigator".len();
    let rest = &reply[body_start..];
    let (body, after) = match rest.find("```") {
        Some(end) => (&rest[..end], &rest[end + 3..]),
        None => (rest, ""),
    };
    let text = format!("{}{}", &reply[..start], after).trim().to_string();
    let parsed = serde_json::from_str::<Changes>(body.trim()).map_err(|e| e.to_string());
    (text, Some(parsed))
}

/// Applies node upserts and removals to `nodes`. `active`: when a thread was
/// last active, `None` for an id that may not be linked. Returns how many
/// nodes changed.
pub fn apply_nodes(
    nodes: &mut Vec<NavNode>,
    ups: &[Value],
    remove: &[String],
    active: impl Fn(&str) -> Option<i64>,
    now: i64,
) -> usize {
    let mut n = 0;
    let mut made: HashSet<String> = HashSet::new();
    let mut solved: Vec<String> = Vec::new();
    for v in ups {
        let Some(id) = v.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        if id.trim().is_empty() {
            continue;
        }
        let i = match nodes.iter().position(|x| x.id == id) {
            Some(i) => i,
            None => {
                nodes.push(NavNode {
                    id: id.clone(),
                    parent: None,
                    title: String::new(),
                    kind: NodeKind::Step,
                    state: NodeState::Open,
                    note: None,
                    threads: Vec::new(),
                    suggest: None,
                    order: 0,
                    created_at: now,
                    updated_at: now,
                });
                made.insert(id.clone());
                nodes.len() - 1
            }
        };
        let node = &mut nodes[i];
        let before = node.clone();
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let opt = |k: &str| -> Option<Option<String>> {
            match v.get(k) {
                None => None,
                Some(Value::Null) => Some(None),
                Some(x) => Some(
                    x.as_str()
                        .map(str::to_string)
                        .filter(|s| !s.trim().is_empty()),
                ),
            }
        };
        if let Some(t) = text("title") {
            node.title = t;
        }
        if let Some(p) = opt("parent") {
            node.parent = p.filter(|p| *p != id);
        }
        if let Some(k) = v
            .get("kind")
            .and_then(|k| serde_json::from_value(k.clone()).ok())
        {
            node.kind = k;
        }
        if let Some(s) = v
            .get("state")
            .and_then(|k| serde_json::from_value(k.clone()).ok())
        {
            node.state = s;
        }
        if let Some(x) = opt("note") {
            node.note = x;
        }
        if let Some(x) = opt("suggest") {
            node.suggest = x;
        }
        if let Some(o) = v.get("order").and_then(Value::as_i64) {
            node.order = o;
        }
        if let Some(ts) = v.get("threads").and_then(Value::as_array) {
            let mut list: Vec<ThreadId> = Vec::new();
            for t in ts.iter().filter_map(Value::as_str) {
                if active(t).is_some() && !list.iter().any(|x| x == t) {
                    list.push(t.to_string());
                }
            }
            node.threads = list;
        }
        if node.title.trim().is_empty() {
            node.title = "(untitled)".into();
        }
        if node.state.over() && !before.state.over() {
            if v.get("suggest").is_none() {
                node.suggest = None;
            }
            if node.kind == NodeKind::Blocker {
                solved.extend(node.parent.clone());
            }
        }
        if *node != before {
            node.updated_at = now;
            n += 1;
        }
    }
    // The parent of its last solved blocker isn't blocked any more, unless
    // the reply says what it is.
    for p in solved {
        let said = ups
            .iter()
            .any(|v| v["id"].as_str() == Some(&p) && v.get("state").is_some());
        let blocked = nodes.iter().any(|x| {
            x.parent.as_ref() == Some(&p) && x.kind == NodeKind::Blocker && !x.state.over()
        });
        if let Some(x) = nodes.iter_mut().find(|x| x.id == p)
            && x.state == NodeState::Blocked
            && !said
            && !blocked
        {
            x.state = NodeState::Open;
            x.updated_at = now;
        }
    }
    // A new node is as old as its work, so last week's doesn't show up as
    // today's: its threads' last activity, else its (also new) parent's.
    let parents: HashMap<String, Option<String>> = nodes
        .iter()
        .map(|x| (x.id.clone(), x.parent.clone()))
        .collect();
    let of_threads: HashMap<String, i64> = nodes
        .iter()
        .filter_map(|x| {
            let at = x.threads.iter().filter_map(|t| active(t)).max()?;
            Some((x.id.clone(), at))
        })
        .collect();
    for x in nodes.iter_mut().filter(|x| made.contains(&x.id)) {
        let mut cur = Some(x.id.clone());
        for _ in 0..=parents.len() {
            let Some(id) = cur.filter(|id| made.contains(id)) else {
                break;
            };
            if let Some(at) = of_threads.get(&id) {
                x.updated_at = *at;
                break;
            }
            cur = parents.get(&id).cloned().flatten();
        }
    }
    for id in remove {
        let Some(i) = nodes.iter().position(|x| x.id == *id) else {
            continue;
        };
        let gone = nodes.remove(i);
        for c in nodes.iter_mut().filter(|c| c.parent.as_deref() == Some(id)) {
            c.parent = gone.parent.clone();
        }
        n += 1;
    }
    // A parent that doesn't exist, or a loop: the node becomes a root.
    let ids: HashSet<String> = nodes.iter().map(|x| x.id.clone()).collect();
    for node in nodes.iter_mut() {
        if node.parent.as_ref().is_some_and(|p| !ids.contains(p)) {
            node.parent = None;
        }
    }
    for i in 0..nodes.len() {
        let mut cur = nodes[i].parent.clone();
        let mut steps = 0;
        while let Some(p) = cur {
            if p == nodes[i].id || steps > nodes.len() {
                nodes[i].parent = None;
                break;
            }
            cur = nodes
                .iter()
                .find(|x| x.id == p)
                .and_then(|x| x.parent.clone());
            steps += 1;
        }
    }
    n
}

pub fn excerpt(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{cut}…")
}

fn when(ms: i64) -> String {
    match Local.timestamp_millis_opt(ms).single() {
        Some(t) => t.format("%a %d %b %H:%M").to_string(),
        None => "?".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn splits_the_changes_block_off() {
        let r = "Placed the SSH work under Rocky PC.\n\n```navigator\n{\"remove\": [\"x\"]}\n```\n";
        let (text, ch) = split_reply(r);
        assert_eq!(text, "Placed the SSH work under Rocky PC.");
        assert_eq!(ch.unwrap().unwrap().remove, vec!["x".to_string()]);
        let (text, ch) = split_reply("Just words.");
        assert_eq!(text, "Just words.");
        assert!(ch.is_none());
        let (_, ch) = split_reply("x\n```navigator\n{oops\n```");
        assert!(ch.unwrap().is_err());
    }

    #[test]
    fn upserts_merge_and_removals_reparent() {
        let mut nodes = Vec::new();
        let ups = vec![
            json!({"id": "g", "title": "Rocky PC works", "kind": "goal", "state": "active", "threads": ["t1", "nope"]}),
            json!({"id": "s", "parent": "g", "title": "Try fix 2", "state": "blocked"}),
            json!({"id": "b", "parent": "s", "title": "SSH", "kind": "blocker"}),
        ];
        let known = |t: &str| t.starts_with('t').then_some(1);
        assert_eq!(apply_nodes(&mut nodes, &ups, &[], known, 1), 3);
        assert_eq!(nodes[0].threads, vec!["t1".to_string()]);
        assert_eq!(nodes[0].kind, NodeKind::Goal);
        // Only the fields given change.
        apply_nodes(
            &mut nodes,
            &[json!({"id": "g", "state": "done"})],
            &[],
            known,
            2,
        );
        assert_eq!(nodes[0].title, "Rocky PC works");
        assert_eq!(nodes[0].state, NodeState::Done);
        assert_eq!(nodes[0].updated_at, 2);
        // Unchanged: not touched.
        assert_eq!(
            apply_nodes(
                &mut nodes,
                &[json!({"id": "s", "title": "Try fix 2"})],
                &[],
                known,
                3
            ),
            0
        );
        apply_nodes(&mut nodes, &[], &["s".into()], known, 4);
        assert_eq!(
            nodes
                .iter()
                .find(|n| n.id == "b")
                .unwrap()
                .parent
                .as_deref(),
            Some("g")
        );
        // A loop is broken.
        apply_nodes(
            &mut nodes,
            &[json!({"id": "g", "parent": "b"})],
            &[],
            known,
            5,
        );
        assert!(nodes.iter().any(|n| n.parent.is_none()));
    }

    #[test]
    fn a_solved_blocker_frees_its_parent() {
        let mut nodes = Vec::new();
        let none = |_: &str| None;
        let mut say = |v: Value, now| {
            apply_nodes(&mut nodes, v.as_array().unwrap(), &[], none, now);
            nodes.clone()
        };
        say(
            json!([
                {"id": "s", "title": "Fix 2", "state": "blocked"},
                {"id": "a", "parent": "s", "kind": "blocker", "suggest": "Try the key"},
                {"id": "b", "parent": "s", "kind": "blocker"},
            ]),
            1,
        );
        let n = say(json!([{"id": "a", "state": "done"}]), 2);
        assert_eq!((n[0].state, &n[1].suggest), (NodeState::Blocked, &None));
        let n = say(json!([{"id": "b", "state": "dropped"}]), 3);
        assert_eq!((n[0].state, n[0].updated_at), (NodeState::Open, 3));
        // What the reply says about the parent wins.
        say(
            json!([{"id": "s", "state": "blocked"}, {"id": "b", "state": "open"}]),
            4,
        );
        let n = say(
            json!([{"id": "b", "state": "done"}, {"id": "s", "state": "blocked"}]),
            5,
        );
        assert_eq!(n[0].state, NodeState::Blocked);
    }

    #[test]
    fn a_new_node_is_as_old_as_its_work() {
        let mut nodes = Vec::new();
        let active = |t: &str| (t == "t").then_some(10);
        apply_nodes(
            &mut nodes,
            &[
                json!({"id": "g", "threads": ["t"]}),
                json!({"id": "s", "parent": "g"}),
                json!({"id": "asked"}),
            ],
            &[],
            active,
            100,
        );
        let at = |n: &[NavNode]| n.iter().map(|n| n.updated_at).collect::<Vec<_>>();
        assert_eq!(at(&nodes), [10, 10, 100]);
        // From then on, when it changed; a step added later is new.
        apply_nodes(
            &mut nodes,
            &[
                json!({"id": "s", "state": "done"}),
                json!({"id": "later", "parent": "g"}),
            ],
            &[],
            active,
            200,
        );
        assert_eq!(at(&nodes), [10, 200, 100, 200]);
    }

    #[test]
    fn looks_at_the_users_threads_newest_tree_first() {
        let thread = |id: &str, tree: &str, at: i64| {
            let mut t: Thread = serde_json::from_value(json!({
                "id": id, "backend": "claude", "session_id": "s", "cwd": "/w",
                "tree_id": tree, "state": "idle", "created_at": at, "updated_at": at,
                "last_answer_line": "ok",
            }))
            .unwrap();
            t.parent_id = (id != tree).then(|| tree.into());
            t
        };
        let mut found = thread("found", "found", 90);
        found.imported = true;
        let mut opened = thread("opened", "opened", 60);
        (opened.imported, opened.visited_at) = (true, 5);
        opened.last_answer_line = None;
        let mut work = thread("work", "work", 70);
        work.work = true;
        let threads: HashMap<ThreadId, Thread> = [
            thread("a", "a", 20),
            thread("a2", "a", 80),
            thread("b", "b", 50),
            thread("old", "old", 5),
            found,
            opened,
            work,
        ]
        .into_iter()
        .map(|t| (t.id.clone(), t))
        .collect();
        let ids = |seen: &[(&str, i64)]| {
            let seen = seen.iter().map(|(i, at)| (i.to_string(), *at)).collect();
            changed(&threads, &seen, 10, Some(false))
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&[]), ["a", "a2", "opened", "b"]);
        assert_eq!(ids(&[("a", 20), ("a2", 79), ("b", 50)]), ["a2", "opened"]);
    }

    #[test]
    fn days_start_at_four() {
        let t = Local
            .with_ymd_and_hms(2026, 12, 24, 3, 30, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(day_of(t), "2026-12-23");
        let t = Local
            .with_ymd_and_hms(2026, 12, 24, 4, 30, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(day_of(t), "2026-12-24");
    }
}
