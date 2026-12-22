//! Background tasks of a thread: subagents, background commands and
//! workflow runs that Claude Code reports with its `system/task_*` events.
//! They are listed on the thread ([`Thread::tasks`](crate::Thread::tasks)),
//! so a `ThreadUpdated` carries the whole list whenever it changes.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// A Bash command run in the background (`local_bash`).
    Bash,
    /// A subagent started with the Agent tool (`local_agent`).
    Agent,
    /// A Workflow run (`local_workflow`): phases of agents.
    Workflow,
    /// Anything else Claude Code tracks as a task (MCP tasks, teammates...).
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Running,
    Completed,
    Failed,
    /// Killed, or its `claude` process went away.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Waiting for a free slot: up next.
    Queued,
    Running,
    Done,
    Failed,
}

/// One phase of a workflow, with how many of its agents are done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPhase {
    pub title: String,
    /// Agents that finished (failed ones included).
    pub done: u32,
    pub total: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub running: u32,
}

impl TaskPhase {
    /// No agent of it has started yet.
    pub fn is_up_next(&self) -> bool {
        self.done == 0 && self.running == 0
    }
    pub fn is_finished(&self) -> bool {
        self.total > 0 && self.done >= self.total
    }
}

/// A workflow agent that is running or queued (finished ones are only
/// counted, in their phase).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAgent {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    pub state: AgentState,
    /// What it is doing now, e.g. the tool it last called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTask {
    /// Claude Code's task id.
    pub id: String,
    pub kind: TaskKind,
    /// The task's description, or the workflow's name.
    pub name: String,
    /// The subagent type of an agent (`general-purpose`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// A workflow's name (its script's `meta.name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    pub status: TaskStatus,
    /// Unix milliseconds.
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    /// One-line status while running, or the outcome once finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tool_uses: u32,
    /// Workflows: their phases in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<TaskPhase>,
    /// Workflows: the agents running or queued now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<TaskAgent>,
}

impl BackgroundTask {
    pub fn is_running(&self) -> bool {
        self.status == TaskStatus::Running
    }

    /// Milliseconds it ran (so far, at `now_ms`).
    pub fn elapsed_ms(&self, now_ms: i64) -> i64 {
        (self.ended_at.unwrap_or(now_ms) - self.started_at).max(0)
    }

    /// Agents done and in total, over every phase.
    pub fn agents_done(&self) -> (u32, u32) {
        self.phases
            .iter()
            .fold((0, 0), |(d, t), p| (d + p.done, t + p.total))
    }

    /// What comes next: the first phase nothing has started in, else the
    /// first queued agent.
    pub fn up_next(&self) -> Option<String> {
        if !self.is_running() {
            return None;
        }
        let started = self.phases.iter().any(|p| !p.is_up_next());
        if let Some(p) = self
            .phases
            .iter()
            .find(|p| p.is_up_next())
            .filter(|_| started)
        {
            return Some(p.title.clone());
        }
        self.agents
            .iter()
            .find(|a| a.state == AgentState::Queued)
            .map(|a| a.label.clone())
    }
}

/// "4s", "2m 05s", "1h 03m".
pub fn format_elapsed(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// The id a workflow agent's trace is asked for with (`ReadTrace`): the
/// workflow task's id and the agent's label. Workflow agents have no id of
/// their own in the task events.
pub fn workflow_agent_id(workflow: &str, label: &str) -> String {
    format!("{workflow}/{label}")
}

/// A [`workflow_agent_id`] taken apart: (workflow task id, agent label).
pub fn split_workflow_agent_id(id: &str) -> Option<(&str, &str)> {
    id.split_once('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> BackgroundTask {
        BackgroundTask {
            id: "w1".into(),
            kind: TaskKind::Workflow,
            name: "review".into(),
            agent_type: None,
            workflow: Some("review".into()),
            status: TaskStatus::Running,
            started_at: 1_000,
            ended_at: None,
            summary: None,
            last_tool: None,
            tool_uses: 0,
            phases: vec![
                TaskPhase {
                    title: "Scout".into(),
                    done: 2,
                    total: 3,
                    failed: 0,
                    running: 1,
                },
                TaskPhase {
                    title: "Fix".into(),
                    done: 0,
                    total: 0,
                    failed: 0,
                    running: 0,
                },
            ],
            agents: vec![],
        }
    }

    #[test]
    fn progress_and_up_next() {
        let t = task();
        assert_eq!(t.agents_done(), (2, 3));
        assert_eq!(t.up_next().as_deref(), Some("Fix"));
        assert_eq!(t.elapsed_ms(66_000), 65_000);
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["kind"], "workflow");
        assert!(json.get("ended_at").is_none());
        assert!(json["phases"][1].get("failed").is_none());
        let back: BackgroundTask = serde_json::from_value(json).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn elapsed_format() {
        assert_eq!(format_elapsed(4_200), "4s");
        assert_eq!(format_elapsed(125_000), "2m 05s");
        assert_eq!(format_elapsed(3_780_000), "1h 03m");
    }
}
