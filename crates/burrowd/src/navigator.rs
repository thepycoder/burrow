//! The navigator (docs/NAVIGATOR.md): what it is told, what it is sent, and
//! reading the changes it answers with. Its document (graph, log, scope,
//! days) lives in burrow.db's `navigator` table as JSON, one per side.
//! [`crate::core::Daemon`] runs its turns (`core/navigator.rs`).

use std::collections::HashMap;

use burrow_protocol::navigator::{
    NavCandidate, NavChat, NavLogEntry, NavNode, NodeKind, NodeState,
};
use burrow_protocol::{Thread, ThreadId, ThreadState};
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A day starts at 04:00, so a late night stays on the day before.
pub const DAY_STARTS_HOUR: i64 = 4;
/// Sessions older than this aren't offered for the scope.
pub const CANDIDATE_WINDOW_MS: i64 = 14 * 24 * 60 * 60 * 1000;
/// Day summaries handed to a new day's session.
pub const SUMMARY_DAYS: usize = 7;
/// Log entries kept.
const LOG_KEEP: usize = 200;
/// Threads described in one update, at most (the rest are only counted).
pub const DELTA_MAX: usize = 40;

/// What the navigator is told at the start of each day's session.
pub const INSTRUCTIONS: &str = r#"You are the user's navigator in Burrow, the app they use to work with AI agents. You live in a window of your own beside it. The user turns to you to zoom out: what are they actually trying to get done, which parts are done, what blocks what, and where are they now.

The user works in sessions. A session is a tree of threads: they start it with something in mind, then branch (a passage branch is about one passage of its parent; a checkpoint branch takes one direction from the end of a turn). Work often goes deep: a goal needs a fix, the fix is blocked by something, solving that needs something else. They lose the big picture down there. Your job is to keep it: a graph of their goals, the steps under them, the blockers, the questions that are theirs, and which threads work on which.

How to find goals: a goal usually comes from the first prompt of a session, and new sub-goals at the junctions: where a branch is made, and where a thread turns to something new. A goal may span several sessions and branches; a branch may be a dead end that was given up. Read the threads with the burrow tools (burrow_tree, burrow_read_thread, burrow_read_conclusion, burrow_sessions...) to understand them, but only the sessions in your scope unless the user asks for more. Read only what you need: each update lists what changed.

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
- state: open, active (being worked on now), blocked, waiting (on the user), done, parked, dropped (tried and given up). Keep exactly the nodes being worked on right now active.
- threads: the Burrow thread ids working on the node, the main one first. Every thread in scope should end up on some node; a thread may sit on several.
- suggest: a short hint shown on a node, e.g. when its blocker is solved: "SSH works now: back to fix 2". Clear it (null) once it's stale.
- Titles at most eight words, in the user's language. A goal's title says what they want, not what was done.
- remove only nodes that were wrong; finished work stays, as done.
- day_summary: write it every turn, for the whole day so far; tomorrow's session gets it.
- Topics: file a session only under a fitting existing topic, or a new one when it's clearly a new subject; leave it when unsure.

Messages from Burrow arrive between <burrow-update> tags: what changed in your scope since the last update. Messages from the user come after them."#;

/// One day's session of a side.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Day {
    /// "2026-12-24".
    pub day: String,
    pub thread: ThreadId,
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
    pub scope: Vec<ThreadId>,
    #[serde(default)]
    pub days: Vec<Day>,
    /// When the last update was sent.
    #[serde(default)]
    pub updated_at: Option<i64>,
    /// Each thread's `updated_at` as the last update described it.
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

/// The day `ms` belongs to, by local time, starting at [`DAY_STARTS_HOUR`].
pub fn day_of(ms: i64) -> String {
    let shifted = ms - DAY_STARTS_HOUR * 60 * 60 * 1000;
    match Local.timestamp_millis_opt(shifted).single() {
        Some(t) => t.format("%Y-%m-%d").to_string(),
        None => String::new(),
    }
}

/// Whether `t` may be in a navigator's scope or graph: a thread the user
/// works in, of the navigator's side (`None`: no work windows, any side).
pub fn visible(t: &Thread, side: Option<bool>) -> bool {
    !t.is_navigator() && !t.archived && side.is_none_or(|w| t.work == w)
}

/// The sessions to choose a scope from: roots of the last
/// [`CANDIDATE_WINDOW_MS`], latest first (a tree counts as active when any
/// of its threads is).
pub fn candidates(
    threads: &HashMap<ThreadId, Thread>,
    topic_name: impl Fn(&str) -> Option<String>,
    side: Option<bool>,
    now: i64,
) -> Vec<NavCandidate> {
    let mut latest: HashMap<&str, i64> = HashMap::new();
    for t in threads.values().filter(|t| visible(t, side)) {
        let e = latest.entry(t.tree_id.as_str()).or_default();
        *e = (*e).max(t.updated_at);
    }
    let mut out: Vec<NavCandidate> = threads
        .values()
        .filter(|t| visible(t, side) && t.is_root() && t.last_answer_line.is_some())
        .filter_map(|t| {
            let at = *latest.get(t.tree_id.as_str())?;
            (now - at < CANDIDATE_WINDOW_MS).then(|| NavCandidate {
                thread: t.id.clone(),
                title: title_of(t),
                topic: t.topic.as_deref().and_then(&topic_name),
                updated_at: at,
            })
        })
        .collect();
    out.sort_by_key(|c| std::cmp::Reverse((c.updated_at, c.thread.clone())));
    out
}

pub fn title_of(t: &Thread) -> String {
    t.title
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| t.anchor.as_ref().map(|a| excerpt(&a.quote, 80)))
        .unwrap_or_else(|| "(untitled)".into())
}

/// The threads of the scope's trees, of this side.
pub fn in_scope<'a>(
    threads: &'a HashMap<ThreadId, Thread>,
    scope: &[ThreadId],
    side: Option<bool>,
) -> Vec<&'a Thread> {
    let trees: std::collections::HashSet<&str> = scope
        .iter()
        .filter_map(|id| threads.get(id))
        .map(|t| t.tree_id.as_str())
        .collect();
    let mut out: Vec<&Thread> = threads
        .values()
        .filter(|t| visible(t, side) && trees.contains(t.tree_id.as_str()))
        .collect();
    out.sort_by_key(|t| (t.created_at, t.id.clone()));
    out
}

/// The threads in scope that changed since the last update.
pub fn changed<'a>(scoped: &[&'a Thread], seen: &HashMap<ThreadId, i64>) -> Vec<&'a Thread> {
    scoped
        .iter()
        .copied()
        .filter(|t| t.last_answer_line.is_some() || t.state.is_busy())
        .filter(|t| seen.get(&t.id).is_none_or(|at| t.updated_at > *at))
        .collect()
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

/// The `<burrow-update>` block: what changed in scope.
pub fn update_block(lines: &[String], more: usize, scope_titles: &[String]) -> String {
    let mut s = String::from("<burrow-update>\n");
    s.push_str(&format!(
        "Your scope: {} session(s): {}.\n",
        scope_titles.len(),
        scope_titles.join("; ")
    ));
    if lines.is_empty() {
        s.push_str("Nothing changed since the last update.\n");
    } else {
        s.push_str("Changed since the last update:\n");
        for l in lines {
            s.push_str(l);
            s.push('\n');
        }
        if more > 0 {
            s.push_str(&format!(
                "... and {more} more threads changed (see burrow_tree / burrow_sessions).\n"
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

/// Applies node upserts and removals to `nodes`. `known`: whether a thread
/// id may be linked. Returns how many nodes changed.
pub fn apply_nodes(
    nodes: &mut Vec<NavNode>,
    ups: &[Value],
    remove: &[String],
    known: impl Fn(&str) -> bool,
    now: i64,
) -> usize {
    let mut n = 0;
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
                if known(t) && !list.iter().any(|x| x == t) {
                    list.push(t.to_string());
                }
            }
            node.threads = list;
        }
        if node.title.trim().is_empty() {
            node.title = "(untitled)".into();
        }
        if *node != before {
            node.updated_at = now;
            n += 1;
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
    let ids: std::collections::HashSet<String> = nodes.iter().map(|x| x.id.clone()).collect();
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
        let known = |t: &str| t.starts_with('t');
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
