//! Antigravity's subagents, from what the CLI writes (seen on 1.6.1): ACP
//! shows only the `invoke_subagent` call (`Prompt`, `Role`, `TypeName`),
//! with no result and nothing of the subagent's own steps.
//!
//! - Each subagent is a conversation of its own, `brain/<id>/`, with its
//!   log like any other (its trace).
//! - The parent's `brain/<parent>/.system_generated/subagents/<id>.json`
//!   names it: `{conversationId, subagentDescriptor: {typeName, role},
//!   state, spawnStepIndex}` (`state` stays `SUBAGENT_STATE_ALIVE`).
//! - Its report reaches the parent as a `SYSTEM_MESSAGE` step whose
//!   content has `sender=<id>` and the report after `content=`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// A subagent the parent started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawned {
    pub id: String,
    pub role: String,
    pub type_name: Option<String>,
}

/// `brain/<parent>/.system_generated/subagents`.
pub fn dir(brain: &Path, parent: &str) -> PathBuf {
    brain
        .join(parent)
        .join(".system_generated")
        .join("subagents")
}

/// The subagents conversation `parent` started, in the order it did.
pub fn spawned(brain: &Path, parent: &str) -> Vec<Spawned> {
    let Ok(rd) = std::fs::read_dir(dir(brain, parent)) else {
        return Vec::new();
    };
    let mut out: Vec<(u64, Spawned)> = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|e| {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok()?;
            let id = v.get("conversationId")?.as_str()?.to_string();
            let d = v.get("subagentDescriptor");
            let field = |k: &str| {
                d.and_then(|d| d.get(k))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            };
            let step = v.get("spawnStepIndex").and_then(Value::as_u64);
            Some((
                step.unwrap_or(u64::MAX),
                Spawned {
                    role: field("role").unwrap_or("Subagent").to_string(),
                    type_name: field("typeName").map(str::to_string),
                    id,
                },
            ))
        })
        .collect();
    out.sort_by_key(|(n, _)| *n);
    out.into_iter().map(|(_, s)| s).collect()
}

/// Whether `id` is a subagent conversation `parent` started.
pub fn is_child(brain: &Path, parent: &str, id: &str) -> bool {
    dir(brain, parent).join(format!("{id}.json")).is_file()
}

/// The reports subagents sent the parent, by sender, from the parent's
/// log text (the last one of each).
pub fn reports(log: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in log.lines().filter(|l| l.contains("sender=")) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("SYSTEM_MESSAGE") {
            continue;
        }
        let Some(c) = v.get("content").and_then(Value::as_str) else {
            continue;
        };
        let Some(at) = c.find("sender=") else {
            continue;
        };
        let sender: String = c[at + 7..]
            .chars()
            .take_while(|ch| !ch.is_whitespace())
            .collect();
        if sender == "system" || sender.is_empty() {
            continue;
        }
        let body = c.split_once("content=").map_or("", |(_, b)| b);
        let body = body.split("</SYSTEM_MESSAGE>").next().unwrap_or("").trim();
        out.insert(sender, body.to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagents_and_their_reports() {
        let brain = tempfile::tempdir().unwrap();
        let d = dir(brain.path(), "P");
        std::fs::create_dir_all(&d).unwrap();
        for (id, step, role) in [("c2", 5, "Second"), ("c1", 2, "Echoer")] {
            std::fs::write(
                d.join(format!("{id}.json")),
                format!(
                    r#"{{"conversationId":"{id}","subagentDescriptor":{{"typeName":"research","role":"{role}"}},"state":"SUBAGENT_STATE_ALIVE","spawnStepIndex":{step},"workspaceUris":["file:///w"]}}"#
                ),
            )
            .unwrap();
        }
        let s = spawned(brain.path(), "P");
        assert_eq!(
            s.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["c1", "c2"]
        );
        assert_eq!(s[0].role, "Echoer");
        assert_eq!(s[0].type_name.as_deref(), Some("research"));
        assert!(is_child(brain.path(), "P", "c1"));
        assert!(!is_child(brain.path(), "P", "c3"));
        assert!(spawned(brain.path(), "Q").is_empty());

        let log = [
            r#"{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-22T09:09:30Z sender=c1 priority=MESSAGE_PRIORITY_HIGH content=hello-from-sub\n</SYSTEM_MESSAGE>"}"#,
            r#"{"step_index":9,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=system priority=MESSAGE_PRIORITY_LOW content=[Notice] All your subagents and background tasks have been stopped\n</SYSTEM_MESSAGE>"}"#,
        ]
        .join("\n");
        let r = reports(&log);
        assert_eq!(r.get("c1").map(String::as_str), Some("hello-from-sub"));
        assert_eq!(r.len(), 1);
    }
}
