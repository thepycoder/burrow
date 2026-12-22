//! Claude Code's plan, from its to-do tools: `TodoWrite` (the whole list
//! each call) or the task list of `TaskCreate` / `TaskUpdate` (one task
//! per call; Claude Code 2.1.353 offers these when
//! `CLAUDE_CODE_ENABLE_TODO_TOOLS` is set, and no to-do tool otherwise).
//!
//! A call counts once its result says it worked; the tracker is fed the
//! calls and results in order, from the stream or from the transcript.

use std::collections::HashMap;

use burrow_protocol::{PlanStatus, PlanStep};
use serde_json::Value;

/// The tools that change the plan.
pub const TOOLS: &[&str] = &["TodoWrite", "TaskCreate", "TaskUpdate"];

pub fn is_plan_tool(name: &str) -> bool {
    TOOLS.contains(&name)
}

#[derive(Debug, Clone, Default)]
pub struct PlanTracker {
    /// Calls waiting for their result: tool name and input, by tool use id.
    calls: HashMap<String, (String, Value)>,
    /// The plan, each step with its task id (`TaskCreate`'s; none for
    /// `TodoWrite` steps).
    steps: Vec<(Option<String>, PlanStep)>,
    /// A to-do tool has worked in this session.
    used: bool,
}

impl PlanTracker {
    /// A tool call. Only the to-do tools are kept.
    pub fn tool_use(&mut self, id: &str, name: &str, input: &Value) {
        if is_plan_tool(name) {
            self.calls
                .insert(id.to_string(), (name.to_string(), input.clone()));
        }
    }

    /// A tool result, with the tool's structured result where there is one
    /// (`tool_use_result` on the stream, `toolUseResult` in the
    /// transcript). Whether the plan changed.
    pub fn tool_result(&mut self, id: &str, is_error: bool, result: Option<&Value>) -> bool {
        let Some((name, input)) = self.calls.remove(id) else {
            return false;
        };
        if is_error {
            return false;
        }
        let before = self.steps.clone();
        let was_used = std::mem::replace(&mut self.used, true);
        match name.as_str() {
            "TodoWrite" => {
                self.steps = crate::plan::todos(&input)
                    .into_iter()
                    .map(|s| (None, s))
                    .collect();
            }
            "TaskCreate" => {
                let text = input
                    .get("subject")
                    .or_else(|| input.get("description"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if !text.is_empty() {
                    let task_id = result
                        .and_then(|r| r.pointer("/task/id"))
                        .and_then(id_string)
                        .unwrap_or_else(|| self.next_id());
                    self.steps.push((
                        Some(task_id),
                        PlanStep {
                            text: text.to_string(),
                            status: PlanStatus::Pending,
                            active: active_form(&input),
                        },
                    ));
                }
            }
            "TaskUpdate" => {
                let task_id = input.get("taskId").and_then(id_string);
                let Some(i) = self
                    .steps
                    .iter()
                    .position(|(id, _)| id.is_some() && *id == task_id)
                else {
                    return !was_used;
                };
                if let Some(s) = input.get("status").and_then(Value::as_str) {
                    match crate::plan::status(s) {
                        Some(st) => self.steps[i].1.status = st,
                        None => {
                            self.steps.remove(i);
                            return true;
                        }
                    }
                }
                let step = &mut self.steps[i].1;
                if let Some(t) = input
                    .get("subject")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    step.text = t.to_string();
                }
                if let Some(a) = active_form(&input) {
                    step.active = Some(a);
                }
            }
            _ => {}
        }
        !was_used || self.steps != before
    }

    /// The plan, once a to-do tool has worked; `None` before.
    pub fn plan(&self) -> Option<Vec<PlanStep>> {
        self.used
            .then(|| self.steps.iter().map(|(_, s)| s.clone()).collect())
    }

    /// A task id for a `TaskCreate` whose result names none: Claude Code
    /// numbers tasks 1, 2, … per session.
    fn next_id(&self) -> String {
        let n = self
            .steps
            .iter()
            .filter_map(|(id, _)| id.as_deref()?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        (n + 1).to_string()
    }
}

fn id_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn active_form(input: &Value) -> Option<String> {
    input
        .get("activeForm")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn texts(p: &[PlanStep]) -> Vec<(&str, PlanStatus)> {
        p.iter().map(|s| (s.text.as_str(), s.status)).collect()
    }

    #[test]
    fn task_tools_build_the_list() {
        // Claude Code 2.1.353's calls and results, as on the stream.
        let mut t = PlanTracker::default();
        assert_eq!(t.plan(), None);
        t.tool_use(
            "c1",
            "TaskCreate",
            &json!({"subject": "Say hello", "description": "Say hello"}),
        );
        t.tool_use(
            "c2",
            "TaskCreate",
            &json!({"subject": "Say bye", "description": "Say bye", "activeForm": "Saying bye"}),
        );
        assert!(t.tool_result(
            "c1",
            false,
            Some(&json!({"task": {"id": "1", "subject": "Say hello", "description": "Say hello"}}))
        ));
        // No structured result: numbered on.
        assert!(t.tool_result("c2", false, None));
        t.tool_use(
            "c3",
            "TaskUpdate",
            &json!({"taskId": "1", "status": "completed"}),
        );
        t.tool_use(
            "c4",
            "TaskUpdate",
            &json!({"taskId": "2", "status": "in_progress"}),
        );
        assert!(t.tool_result(
            "c3",
            false,
            Some(&json!({"success": true, "taskId": "1", "updatedFields": ["status"]}))
        ));
        assert!(t.tool_result("c4", false, None));
        let p = t.plan().unwrap();
        assert_eq!(
            texts(&p),
            [
                ("Say hello", PlanStatus::Completed),
                ("Say bye", PlanStatus::InProgress)
            ]
        );
        assert_eq!(p[1].label(), "Saying bye");
        // A failed call changes nothing; a deleted task leaves.
        t.tool_use(
            "c5",
            "TaskUpdate",
            &json!({"taskId": "2", "status": "completed"}),
        );
        assert!(!t.tool_result("c5", true, None));
        t.tool_use(
            "c6",
            "TaskUpdate",
            &json!({"taskId": "1", "status": "deleted"}),
        );
        assert!(t.tool_result("c6", false, None));
        assert_eq!(
            texts(&t.plan().unwrap()),
            [("Say bye", PlanStatus::InProgress)]
        );
        // Other tools don't count.
        t.tool_use("c7", "Bash", &json!({"command": "ls"}));
        assert!(!t.tool_result("c7", false, None));
    }

    #[test]
    fn todo_write_replaces_the_list() {
        let mut t = PlanTracker::default();
        t.tool_use(
            "c1",
            "TodoWrite",
            &json!({"todos": [
                {"content": "Read", "status": "completed", "activeForm": "Reading"},
                {"content": "Fix", "status": "in_progress", "activeForm": "Fixing"}]}),
        );
        assert!(t.tool_result("c1", false, None));
        assert_eq!(t.plan().unwrap()[1].label(), "Fixing");
        // The same list again: no change.
        t.tool_use(
            "c2",
            "TodoWrite",
            &json!({"todos": [
                {"content": "Read", "status": "completed", "activeForm": "Reading"},
                {"content": "Fix", "status": "in_progress", "activeForm": "Fixing"}]}),
        );
        assert!(!t.tool_result("c2", false, None));
        // An empty list empties the plan.
        t.tool_use("c3", "TodoWrite", &json!({"todos": []}));
        assert!(t.tool_result("c3", false, None));
        assert_eq!(t.plan(), Some(vec![]));
    }
}
