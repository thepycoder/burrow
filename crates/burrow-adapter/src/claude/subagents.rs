//! Where Claude Code keeps its subagents' transcripts, next to the
//! session's `<project>/<session>.jsonl`:
//!
//! - an Agent tool's subagent: `<session>/subagents/agent-<id>.jsonl`, its
//!   id being the task's (`task_id` of its `system/task_*` events);
//! - a workflow's agents: `<session>/subagents/workflows/<run id>/agent-<id>.jsonl`,
//!   each with an `agent-<id>.meta.json` whose `description` is the label
//!   the workflow's progress rows give it. The run id (`wf_…`) is the
//!   `runId` of the Workflow call's result, whose `taskId` is the task's.
//!
//! A workflow agent is asked for as `<workflow task id>/<label>`
//! ([`burrow_protocol::tasks::workflow_agent_id`]).

use std::path::{Path, PathBuf};

use serde_json::Value;

fn is_id(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The transcript of subagent `agent_id` of the session whose transcript
/// is `session` (blocking: a workflow agent is looked up on disk).
pub fn transcript_path(session: &Path, agent_id: &str) -> anyhow::Result<PathBuf> {
    let dir = session.with_extension("").join("subagents");
    if let Some((task, label)) = burrow_protocol::tasks::split_workflow_agent_id(agent_id) {
        anyhow::ensure!(is_id(task), "not a workflow task id: {task}");
        return workflow_agent(session, &dir.join("workflows"), task, label)
            .ok_or_else(|| anyhow::anyhow!("no transcript for workflow agent {label}"));
    }
    anyhow::ensure!(is_id(agent_id), "not a subagent id: {agent_id}");
    Ok(dir.join(format!("agent-{agent_id}.jsonl")))
}

/// The run id of workflow task `task`, from the Workflow call's result in
/// the session's transcript.
fn run_of(session: &Path, task: &str) -> Option<String> {
    let raw = std::fs::read_to_string(session).ok()?;
    let needle = format!("\"taskId\":\"{task}\"");
    raw.lines()
        .rev()
        .filter(|l| l.contains(&needle))
        .find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            let r = v.get("toolUseResult")?;
            (r.get("taskId")?.as_str()? == task)
                .then(|| r.get("runId")?.as_str().map(str::to_string))
                .flatten()
        })
}

/// The transcript of the agent labelled `label` in workflow task `task`'s
/// run (in any run, the latest, when the run isn't found).
fn workflow_agent(session: &Path, workflows: &Path, task: &str, label: &str) -> Option<PathBuf> {
    let runs: Vec<PathBuf> = match run_of(session, task).filter(|r| is_id(r)) {
        Some(run) => vec![workflows.join(run)],
        None => std::fs::read_dir(workflows)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect(),
    };
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for run in runs {
        let Ok(rd) = std::fs::read_dir(&run) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name
                .strip_prefix("agent-")
                .and_then(|n| n.strip_suffix(".meta.json"))
            else {
                continue;
            };
            let meta: Option<Value> = std::fs::read_to_string(e.path())
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok());
            if meta
                .as_ref()
                .and_then(|m| m.get("description"))
                .and_then(Value::as_str)
                != Some(label)
            {
                continue;
            }
            let path = run.join(format!("agent-{id}.jsonl"));
            let at = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| at >= *t) {
                best = Some((at, path));
            }
        }
    }
    best.map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session with a subagent and a workflow run of two agents, laid
    /// out as Claude Code 2.1.353 writes them.
    #[test]
    fn subagents_and_workflow_agents_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s1.jsonl");
        std::fs::write(
            &session,
            r#"{"type":"user","uuid":"u1","toolUseResult":{"status":"async_launched","taskId":"w7q7jg1bg","taskType":"local_workflow","runId":"wf_905ae40a-dcb"}}"#,
        )
        .unwrap();
        let run = dir.path().join("s1/subagents/workflows/wf_905ae40a-dcb");
        let other = dir.path().join("s1/subagents/workflows/wf_00000000-aaa");
        for (d, id, label) in [
            (&run, "a65e92a69efbb95d7", "verify:addons"),
            (&run, "a454cdc5dcce69da5", "scout:docs"),
            (&other, "a1111111111111111", "verify:addons"),
        ] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(
                d.join(format!("agent-{id}.meta.json")),
                format!(r#"{{"agentType":"claude-code-guide","description":"{label}","workflowPhase":"Verify"}}"#),
            )
            .unwrap();
            std::fs::write(d.join(format!("agent-{id}.jsonl")), "").unwrap();
        }
        assert_eq!(
            transcript_path(&session, "a04063cb391661b81").unwrap(),
            dir.path()
                .join("s1/subagents/agent-a04063cb391661b81.jsonl")
        );
        let id = burrow_protocol::tasks::workflow_agent_id("w7q7jg1bg", "verify:addons");
        assert_eq!(
            transcript_path(&session, &id).unwrap(),
            run.join("agent-a65e92a69efbb95d7.jsonl")
        );
        assert!(transcript_path(&session, "w7q7jg1bg/nobody").is_err());
        assert!(transcript_path(&session, "../x").is_err());
        assert!(transcript_path(&session, "../x/verify:addons").is_err());
    }
}
