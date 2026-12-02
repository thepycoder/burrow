//! Claude Code's background tasks, from its stream-json `system` events
//! (seen on 2.1.331):
//!
//! - `task_started` {task_id, task_type, description, is_backgrounded,
//!   subagent_type, workflow_name, owned_by_subagent, ambient, ...}
//! - `task_progress` {task_id, description (what it does now),
//!   last_tool_name, usage {tool_uses, ...}, workflow_progress}: agents and
//!   workflows only. `workflow_progress` is the whole list each time:
//!   `workflow_phase` {index, title} and `workflow_agent` {index, label,
//!   phaseIndex, phaseTitle, state: start|progress|done|error, startedAt,
//!   lastToolName, lastToolSummary, ...} rows.
//! - `task_updated` {task_id, patch {status: running|completed|failed|
//!   killed|..., end_time, error, description, is_backgrounded}}
//! - `task_notification` {task_id, status: completed|failed|stopped,
//!   summary, usage, workflow_progress}: the task is over.
//! - `background_tasks_changed` {tasks: [{task_id, task_type, description,
//!   subagent_type}]}: the whole set of live background tasks.
//!
//! A turn's `result` comes before its background tasks end; each one that
//! ends starts a turn of its own (a new `system/init`). The tasks die with
//! the process.

use std::collections::HashSet;

use burrow_protocol::{AgentState, BackgroundTask, TaskAgent, TaskKind, TaskPhase, TaskStatus};
use serde_json::Value;

/// Finished tasks kept per thread, at most (the oldest go first).
const KEEP_FINISHED: usize = 20;
/// Running or queued workflow agents listed, at most.
const MAX_AGENTS: usize = 12;
/// Longest summary kept, in characters (an agent's is its whole report).
const MAX_SUMMARY: usize = 400;

/// What an event changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    None,
    /// Only what a running task is doing (its tool, its counts).
    Progress,
    /// A task started, ended or changed what it is.
    Status,
}

#[derive(Debug, Clone)]
struct Entry {
    task: BackgroundTask,
    /// Shown: background commands, subagents and workflows; not a
    /// subagent's own foreground commands, nor "ambient" ones.
    shown: bool,
}

/// One thread's tasks, fed the process's events in order.
#[derive(Debug, Clone, Default)]
pub struct TaskBook {
    entries: Vec<Entry>,
    /// Ids of the live background tasks (`background_tasks_changed`).
    background: HashSet<String>,
    /// The process the running tasks belong to.
    generation: u64,
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn kind_of(task_type: &str) -> TaskKind {
    match task_type {
        "local_bash" => TaskKind::Bash,
        "local_agent" => TaskKind::Agent,
        "local_workflow" => TaskKind::Workflow,
        _ => TaskKind::Other,
    }
}

fn status_of(s: &str) -> Option<TaskStatus> {
    Some(match s {
        "running" | "pending" | "paused" => TaskStatus::Running,
        "completed" => TaskStatus::Completed,
        "failed" => TaskStatus::Failed,
        "killed" | "stopped" => TaskStatus::Stopped,
        _ => return None,
    })
}

fn short(s: &str) -> String {
    let s = s.trim();
    match s.char_indices().nth(MAX_SUMMARY) {
        Some((i, _)) => format!("{}…", s[..i].trim_end()),
        None => s.to_string(),
    }
}

/// A workflow's phases (with their agents counted) and its running or
/// queued agents, from a `workflow_progress` list.
fn workflow(rows: &[Value]) -> (Vec<TaskPhase>, Vec<TaskAgent>) {
    let mut phases: Vec<(u64, TaskPhase)> = rows
        .iter()
        .filter(|r| str_of(r, "type") == Some("workflow_phase"))
        .map(|r| {
            let index = r.get("index").and_then(Value::as_u64).unwrap_or(0);
            let title = str_of(r, "title").unwrap_or("").to_string();
            (index, phase(title))
        })
        .collect();
    phases.sort_by_key(|(i, _)| *i);
    let mut agents = Vec::new();
    for r in rows
        .iter()
        .filter(|r| str_of(r, "type") == Some("workflow_agent"))
    {
        let index = r.get("phaseIndex").and_then(Value::as_u64);
        let p = match phases.iter().position(|(i, _)| Some(*i) == index) {
            Some(p) => p,
            // Outside any phase: counted under one of their own.
            None => match phases.iter().position(|(i, _)| *i == u64::MAX) {
                Some(p) => p,
                None => {
                    phases.push((u64::MAX, phase("Agents".into())));
                    phases.len() - 1
                }
            },
        };
        let ph = &mut phases[p].1;
        ph.total += 1;
        let started = r.get("startedAt").is_some_and(|v| !v.is_null());
        let state = match str_of(r, "state") {
            Some("done") => AgentState::Done,
            Some("error") => AgentState::Failed,
            _ if r.get("skipped").and_then(Value::as_bool) == Some(true) => AgentState::Done,
            _ if started => AgentState::Running,
            _ => AgentState::Queued,
        };
        match state {
            AgentState::Done => ph.done += 1,
            AgentState::Failed => {
                ph.done += 1;
                ph.failed += 1;
            }
            AgentState::Running => ph.running += 1,
            AgentState::Queued => {}
        }
        if matches!(state, AgentState::Running | AgentState::Queued) && agents.len() < MAX_AGENTS {
            agents.push(TaskAgent {
                label: str_of(r, "label").unwrap_or("agent").to_string(),
                phase: str_of(r, "phaseTitle").map(str::to_string),
                state,
                activity: str_of(r, "lastToolSummary")
                    .or_else(|| str_of(r, "lastToolName"))
                    .map(short),
            });
        }
    }
    (phases.into_iter().map(|(_, p)| p).collect(), agents)
}

fn phase(title: String) -> TaskPhase {
    TaskPhase {
        title,
        done: 0,
        total: 0,
        failed: 0,
        running: 0,
    }
}

impl TaskBook {
    /// A new process for the thread: what it reports from now on.
    pub fn started(&mut self, generation: u64) {
        self.generation = generation;
        self.background.clear();
    }

    /// The tasks shown, oldest first: all running ones, and the latest
    /// finished ones.
    pub fn list(&self) -> Vec<BackgroundTask> {
        let shown: Vec<&Entry> = self.entries.iter().filter(|e| e.shown).collect();
        let finished = shown.iter().filter(|e| !e.task.is_running()).count();
        let mut skip = finished.saturating_sub(KEEP_FINISHED);
        shown
            .into_iter()
            .filter(|e| {
                if e.task.is_running() || skip == 0 {
                    return true;
                }
                skip -= 1;
                false
            })
            .map(|e| e.task.clone())
            .collect()
    }

    /// A task runs that the process must stay alive for.
    pub fn any_running(&self) -> bool {
        self.entries.iter().any(|e| e.task.is_running())
    }

    /// The process `generation` is gone: its running tasks went with it.
    pub fn process_gone(&mut self, generation: u64, now_ms: i64) -> Change {
        if generation != self.generation {
            return Change::None;
        }
        self.background.clear();
        let mut change = Change::None;
        for e in self.entries.iter_mut().filter(|e| e.task.is_running()) {
            e.task.status = TaskStatus::Stopped;
            e.task.ended_at = Some(now_ms);
            e.task.agents.clear();
            change = Change::Status;
        }
        change
    }

    fn entry(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.task.id == id)
    }

    /// Applies one `system` event (any subtype; others change nothing).
    pub fn apply(&mut self, v: &Value, now_ms: i64) -> Change {
        let id = str_of(v, "task_id").unwrap_or("");
        match str_of(v, "subtype").unwrap_or("") {
            "task_started" if !id.is_empty() => self.on_started(id, v, now_ms),
            "task_progress" if !id.is_empty() => self.on_progress(id, v),
            "task_updated" if !id.is_empty() => self.on_updated(id, v, now_ms),
            "task_notification" if !id.is_empty() => self.on_notification(id, v, now_ms),
            "background_tasks_changed" => self.on_background(v, now_ms),
            _ => Change::None,
        }
    }

    fn on_started(&mut self, id: &str, v: &Value, now_ms: i64) -> Change {
        let kind = kind_of(str_of(v, "task_type").unwrap_or(""));
        let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        let backgrounded = flag("is_backgrounded") || self.background.contains(id);
        let shown = !flag("ambient")
            && match kind {
                TaskKind::Agent | TaskKind::Workflow => true,
                TaskKind::Bash | TaskKind::Other => backgrounded,
            };
        let description = str_of(v, "description").map(str::to_string);
        let workflow = str_of(v, "workflow_name").map(str::to_string);
        let task = BackgroundTask {
            id: id.to_string(),
            kind,
            name: description
                .clone()
                .or_else(|| workflow.clone())
                .unwrap_or_else(|| "Task".into()),
            agent_type: str_of(v, "subagent_type").map(str::to_string),
            workflow,
            status: TaskStatus::Running,
            started_at: now_ms,
            ended_at: None,
            summary: None,
            last_tool: None,
            tool_uses: 0,
            phases: Vec::new(),
            agents: Vec::new(),
        };
        // A resumed agent starts again under its id.
        match self.entry(id) {
            Some(e) => {
                e.task = task;
                e.shown |= shown;
            }
            None => self.entries.push(Entry { task, shown }),
        }
        Change::Status
    }

    fn on_progress(&mut self, id: &str, v: &Value) -> Change {
        let Some(e) = self.entry(id) else {
            return Change::None;
        };
        let t = &mut e.task;
        if !t.is_running() {
            return Change::None;
        }
        let before = t.clone();
        if let Some(d) = str_of(v, "description") {
            t.summary = Some(short(d));
        }
        if let Some(tool) = str_of(v, "last_tool_name") {
            t.last_tool = Some(tool.to_string());
        }
        if let Some(n) = v.pointer("/usage/tool_uses").and_then(Value::as_u64) {
            t.tool_uses = n as u32;
        }
        if let Some(rows) = v.get("workflow_progress").and_then(Value::as_array) {
            (t.phases, t.agents) = workflow(rows);
        }
        if *t == before {
            Change::None
        } else {
            Change::Progress
        }
    }

    fn on_updated(&mut self, id: &str, v: &Value, now_ms: i64) -> Change {
        let patch = v.get("patch").unwrap_or(&Value::Null);
        let Some(e) = self.entry(id) else {
            return Change::None;
        };
        let before = e.task.clone();
        if let Some(s) = str_of(patch, "status").and_then(status_of) {
            e.task.status = s;
            if s != TaskStatus::Running {
                e.task.agents.clear();
                e.task.ended_at.get_or_insert(now_ms);
            }
        }
        if let Some(t) = patch.get("end_time").and_then(Value::as_i64) {
            e.task.ended_at = Some(t);
        }
        if let Some(err) = str_of(patch, "error") {
            e.task.summary = Some(short(err));
        }
        if let Some(d) = str_of(patch, "description") {
            e.task.name = d.to_string();
        }
        if patch.get("is_backgrounded").and_then(Value::as_bool) == Some(true) {
            e.shown = true;
        }
        if e.task == before {
            Change::None
        } else {
            Change::Status
        }
    }

    fn on_notification(&mut self, id: &str, v: &Value, now_ms: i64) -> Change {
        let Some(e) = self.entry(id) else {
            return Change::None;
        };
        let t = &mut e.task;
        t.status = str_of(v, "status")
            .and_then(status_of)
            .filter(|s| *s != TaskStatus::Running)
            .unwrap_or(TaskStatus::Completed);
        t.ended_at.get_or_insert(now_ms);
        if let Some(s) = str_of(v, "summary").filter(|s| !s.trim().is_empty()) {
            t.summary = Some(short(s));
        }
        if let Some(n) = v.pointer("/usage/tool_uses").and_then(Value::as_u64) {
            t.tool_uses = n as u32;
        }
        if let Some(rows) = v.get("workflow_progress").and_then(Value::as_array) {
            t.phases = workflow(rows).0;
        }
        t.agents.clear();
        Change::Status
    }

    fn on_background(&mut self, v: &Value, now_ms: i64) -> Change {
        let listed: Vec<&Value> = v
            .get("tasks")
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        let ids: HashSet<String> = listed
            .iter()
            .filter_map(|t| str_of(t, "task_id"))
            .map(str::to_string)
            .collect();
        let mut change = Change::None;
        for t in listed {
            let Some(id) = str_of(t, "task_id") else {
                continue;
            };
            let ambient = t.get("ambient").and_then(Value::as_bool) == Some(true);
            match self.entry(id) {
                Some(e) => {
                    if !e.shown && !ambient {
                        e.shown = true;
                        change = Change::Status;
                    }
                }
                // Listed before its `task_started` (the usual order).
                None => {
                    self.on_started(id, t, now_ms);
                    if let Some(e) = self.entry(id) {
                        e.shown = !ambient;
                    }
                    change = Change::Status;
                }
            }
        }
        // Gone from the set without a word: over.
        for e in self.entries.iter_mut() {
            if self.background.contains(&e.task.id)
                && !ids.contains(&e.task.id)
                && e.task.is_running()
            {
                e.task.status = TaskStatus::Completed;
                e.task.ended_at = Some(now_ms);
                e.task.agents.clear();
                change = Change::Status;
            }
        }
        self.background = ids;
        change
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sys(subtype: &str, mut v: Value) -> Value {
        v["type"] = json!("system");
        v["subtype"] = json!(subtype);
        v
    }

    /// The events of a real session (2.1.331): a background agent and
    /// command, the agent's own foreground command, then the ends.
    #[test]
    fn agents_and_commands_from_start_to_end() {
        let mut b = TaskBook::default();
        b.started(1);
        let agent = json!({"task_id": "a1", "task_type": "local_agent", "subagent_type": "general-purpose", "description": "Run sleep and echo"});
        assert_eq!(
            b.apply(
                &sys("background_tasks_changed", json!({"tasks": [agent]})),
                1_000
            ),
            Change::Status
        );
        b.apply(
            &sys("task_started", json!({"task_id": "a1", "task_type": "local_agent", "is_backgrounded": true, "subagent_type": "general-purpose", "description": "Run sleep and echo"})),
            1_000,
        );
        b.apply(
            &sys("task_started", json!({"task_id": "b1", "task_type": "local_bash", "is_backgrounded": true, "description": "Sleep 20 seconds"})),
            1_500,
        );
        assert_eq!(
            b.apply(
                &sys("task_progress", json!({"task_id": "a1", "description": "Running Sleep 8 seconds", "last_tool_name": "Bash", "usage": {"tool_uses": 1}})),
                2_000
            ),
            Change::Progress
        );
        // The subagent's own foreground command isn't listed.
        b.apply(
            &sys("task_started", json!({"task_id": "b2", "task_type": "local_bash", "is_backgrounded": false, "owned_by_subagent": true, "parent_task_id": "a1", "description": "Sleep 8"})),
            2_100,
        );
        b.apply(
            &sys(
                "task_notification",
                json!({"task_id": "b2", "status": "completed"}),
            ),
            9_000,
        );
        let l = b.list();
        assert_eq!(
            l.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["a1", "b1"]
        );
        assert_eq!(l[0].agent_type.as_deref(), Some("general-purpose"));
        assert_eq!(l[0].last_tool.as_deref(), Some("Bash"));
        assert_eq!(l[0].tool_uses, 1);
        assert!(b.any_running());

        b.apply(
            &sys(
                "task_updated",
                json!({"task_id": "a1", "patch": {"status": "completed", "end_time": 12_000}}),
            ),
            12_100,
        );
        b.apply(&sys("task_notification", json!({"task_id": "a1", "status": "completed", "summary": "It printed hello.", "usage": {"tool_uses": 2}})), 12_100);
        let a = &b.list()[0];
        assert_eq!(a.status, TaskStatus::Completed);
        assert_eq!(a.ended_at, Some(12_000));
        assert_eq!(a.summary.as_deref(), Some("It printed hello."));
        assert_eq!(a.tool_uses, 2);

        // Stopped: `killed` in the update, `stopped` in the notification.
        b.apply(
            &sys(
                "task_updated",
                json!({"task_id": "b1", "patch": {"status": "killed", "end_time": 15_000}}),
            ),
            15_000,
        );
        b.apply(
            &sys(
                "task_notification",
                json!({"task_id": "b1", "status": "stopped", "summary": "Sleep 20 seconds"}),
            ),
            15_000,
        );
        assert_eq!(b.list()[1].status, TaskStatus::Stopped);
        assert!(!b.any_running());
    }

    #[test]
    fn workflows_count_their_phases_and_agents() {
        let mut b = TaskBook::default();
        b.apply(
            &sys("task_started", json!({"task_id": "w1", "task_type": "local_workflow", "workflow_name": "review", "description": "Review the branch"})),
            0,
        );
        let rows = json!([
            {"type": "workflow_phase", "index": 1, "title": "Scout"},
            {"type": "workflow_phase", "index": 2, "title": "Fix"},
            {"type": "workflow_agent", "index": 1, "label": "scout:a", "phaseIndex": 1, "phaseTitle": "Scout", "state": "done", "startedAt": 5},
            {"type": "workflow_agent", "index": 2, "label": "scout:b", "phaseIndex": 1, "phaseTitle": "Scout", "state": "progress", "startedAt": 6, "lastToolName": "Grep"},
            {"type": "workflow_agent", "index": 3, "label": "scout:c", "phaseIndex": 1, "phaseTitle": "Scout", "state": "error", "startedAt": 7},
            {"type": "workflow_agent", "index": 4, "label": "scout:d", "phaseIndex": 1, "phaseTitle": "Scout", "state": "start"},
        ]);
        b.apply(
            &sys("task_progress", json!({"task_id": "w1", "description": "Scout: scout:b", "workflow_progress": rows})),
            1,
        );
        let w = &b.list()[0];
        assert_eq!(w.name, "Review the branch");
        assert_eq!(w.workflow.as_deref(), Some("review"));
        assert_eq!(
            (
                w.phases[0].done,
                w.phases[0].total,
                w.phases[0].failed,
                w.phases[0].running
            ),
            (2, 4, 1, 1)
        );
        assert_eq!((w.phases[1].done, w.phases[1].total), (0, 0));
        assert_eq!(w.up_next().as_deref(), Some("Fix"));
        let agents: Vec<_> = w
            .agents
            .iter()
            .map(|a| (a.label.as_str(), a.state))
            .collect();
        assert_eq!(
            agents,
            [
                ("scout:b", AgentState::Running),
                ("scout:d", AgentState::Queued)
            ]
        );
        assert_eq!(w.agents[0].activity.as_deref(), Some("Grep"));
        // The same progress again changes nothing.
        assert_eq!(
            b.apply(
                &sys("task_progress", json!({"task_id": "w1", "description": "Scout: scout:b", "workflow_progress": rows})),
                2
            ),
            Change::None
        );
    }

    #[test]
    fn the_process_takes_its_tasks_along() {
        let mut b = TaskBook::default();
        b.started(3);
        b.apply(
            &sys(
                "task_started",
                json!({"task_id": "b1", "task_type": "local_bash", "is_backgrounded": true}),
            ),
            0,
        );
        assert_eq!(b.process_gone(2, 10), Change::None, "an older process");
        assert_eq!(b.process_gone(3, 10), Change::Status);
        let t = &b.list()[0];
        assert_eq!((t.status, t.ended_at), (TaskStatus::Stopped, Some(10)));
        assert_eq!(t.name, "Task");
    }

    #[test]
    fn a_task_leaving_the_set_unannounced_is_over() {
        let mut b = TaskBook::default();
        let set = |ids: &[&str]| {
            sys(
                "background_tasks_changed",
                json!({"tasks": ids.iter().map(|i| json!({"task_id": i, "task_type": "local_bash", "description": i})).collect::<Vec<_>>()}),
            )
        };
        b.apply(&set(&["b1", "b2"]), 0);
        assert_eq!(b.list().len(), 2);
        b.apply(&set(&["b2"]), 5);
        let l = b.list();
        assert_eq!(
            (l[0].status, l[0].ended_at),
            (TaskStatus::Completed, Some(5))
        );
        assert!(l[1].is_running());
    }

    #[test]
    fn only_the_latest_finished_tasks_are_kept() {
        let mut b = TaskBook::default();
        for i in 0..30 {
            let id = format!("a{i}");
            b.apply(
                &sys(
                    "task_started",
                    json!({"task_id": id, "task_type": "local_agent"}),
                ),
                i,
            );
            if i != 3 {
                b.apply(
                    &sys(
                        "task_notification",
                        json!({"task_id": id, "status": "completed"}),
                    ),
                    i,
                );
            }
        }
        let l = b.list();
        assert_eq!(l.len(), KEEP_FINISHED + 1);
        assert_eq!(l[0].id, "a3", "running ones stay");
        assert_eq!(l[1].id, "a10");
    }
}
