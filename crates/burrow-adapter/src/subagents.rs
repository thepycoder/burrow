//! Subagents of agents other than Claude Code, reported as the `system`
//! task events Claude Code sends for its own (see [`crate::claude::tasks`]),
//! so the daemon's task book lists them the same way: `task_started` when
//! one starts (again), `task_progress` per tool call, `task_notification`
//! when it ends, with its last reply as the outcome.
//!
//! Codex (child threads), OpenCode (child sessions) and Antigravity
//! (subagent conversations) feed a [`Children`] what their streams say.

use std::collections::HashMap;

use serde_json::{Value, json};

/// What is known of one subagent.
#[derive(Debug, Clone, Default)]
struct Child {
    name: String,
    agent_type: Option<String>,
    running: bool,
    tool_uses: u32,
    /// Its last reply (or the one streaming), and the message it is from.
    reply: String,
    reply_of: Option<String>,
}

/// A session's subagents, by their id (the task id).
#[derive(Debug, Default)]
pub struct Children(HashMap<String, Child>);

/// The name a subagent is listed under: its path's last part
/// (`/root/echo_sub` → `echo_sub`), else what it was given.
pub fn short_name(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    let last = s.rsplit('/').next().unwrap_or(s).trim();
    let line = last.lines().next().unwrap_or("").trim();
    crate::tool_summary::truncate_chars(line, 80)
}

impl Children {
    pub fn knows(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.0.get(id).is_some_and(|c| c.running)
    }

    pub fn any_running(&self) -> bool {
        self.0.values().any(|c| c.running)
    }

    /// Subagent `id` starts (or starts over): its `task_started`.
    pub fn start(&mut self, id: &str, name: &str, agent_type: Option<&str>) -> Value {
        let c = Child {
            name: if name.trim().is_empty() {
                "Subagent".into()
            } else {
                name.to_string()
            },
            agent_type: agent_type.map(str::to_string),
            running: true,
            ..Child::default()
        };
        let ev = started(id, &c);
        self.0.insert(id.to_string(), c);
        ev
    }

    /// Known subagent `id` works again (a follow-up message): a new
    /// `task_started` under its id, when it had ended.
    pub fn resume(&mut self, id: &str) -> Option<Value> {
        let c = self.0.get_mut(id).filter(|c| !c.running)?;
        c.running = true;
        c.tool_uses = 0;
        c.reply.clear();
        c.reply_of = None;
        Some(started(id, c))
    }

    /// Subagent `id` calls `tool`, doing `doing`: its `task_progress`.
    pub fn tool(&mut self, id: &str, tool: &str, doing: &str) -> Option<Value> {
        self.0.get_mut(id)?.tool_uses += 1;
        self.doing(id, tool, doing)
    }

    /// What subagent `id`'s current call of `tool` does, once known (a
    /// call counted by [`Children::tool`] before its input arrived).
    pub fn doing(&mut self, id: &str, tool: &str, doing: &str) -> Option<Value> {
        let c = self.0.get(id)?;
        let doing = doing.lines().next().unwrap_or("").trim();
        Some(json!({
            "type": "system",
            "subtype": "task_progress",
            "task_id": id,
            "description": if doing.is_empty() { tool } else { doing },
            "last_tool_name": tool,
            "usage": {"tool_uses": c.tool_uses},
        }))
    }

    /// Subagent `id` wrote `text`: a whole message, or (`chunk`) a part of
    /// message `message` that streams.
    pub fn text(&mut self, id: &str, message: Option<&str>, text: &str, chunk: bool) {
        let Some(c) = self.0.get_mut(id) else {
            return;
        };
        let same = message.is_some() && c.reply_of.as_deref() == message;
        if !(chunk && same) {
            c.reply.clear();
        }
        c.reply.push_str(text);
        c.reply_of = message.map(str::to_string);
    }

    /// Subagent `id` ended (`completed`, `failed`, `stopped`): its
    /// `task_notification`, with `outcome` (its reply as the agent reports
    /// it, or an error), else its last reply seen, as the outcome. `None`
    /// when it wasn't running.
    pub fn end(&mut self, id: &str, status: &str, outcome: Option<&str>) -> Option<Value> {
        let c = self.0.get_mut(id).filter(|c| c.running)?;
        c.running = false;
        let summary = outcome
            .filter(|e| !e.trim().is_empty())
            .map(str::to_string)
            .or_else(|| Some(c.reply.trim().to_string()).filter(|r| !r.is_empty()));
        Some(json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": id,
            "status": status,
            "summary": summary,
            "usage": {"tool_uses": c.tool_uses},
        }))
    }
}

fn started(id: &str, c: &Child) -> Value {
    json!({
        "type": "system",
        "subtype": "task_started",
        "task_id": id,
        "task_type": "local_agent",
        "description": c.name,
        "subagent_type": c.agent_type,
        "is_backgrounded": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::tasks::TaskBook;
    use burrow_protocol::TaskStatus;

    #[test]
    fn a_subagent_is_listed_from_start_to_end() {
        let mut c = Children::default();
        let mut book = TaskBook::default();
        let feed = |book: &mut TaskBook, v: Option<Value>| {
            book.apply(&v.unwrap(), 1_000);
        };
        feed(
            &mut book,
            Some(c.start("t1", &short_name("/root/echo_sub"), None)),
        );
        feed(
            &mut book,
            c.tool("t1", "shell", "echo hello-from-sub\nmore"),
        );
        c.text("t1", Some("m1"), "hello", true);
        c.text("t1", Some("m1"), "-from-sub", true);
        assert!(c.end("t2", "completed", None).is_none());
        feed(&mut book, c.end("t1", "completed", None));
        let t = &book.list()[0];
        assert_eq!(t.name, "echo_sub");
        assert_eq!(t.status, TaskStatus::Completed);
        assert_eq!(t.summary.as_deref(), Some("hello-from-sub"));
        assert_eq!(t.tool_uses, 1);
        // Asked again: it runs again, under its id.
        assert!(c.end("t1", "completed", None).is_none());
        feed(&mut book, c.resume("t1"));
        assert!(book.list()[0].is_running());
        c.text("t1", Some("m2"), "first", true);
        c.text("t1", Some("m3"), "second", true);
        feed(&mut book, c.end("t1", "failed", Some("quota")));
        assert_eq!(book.list()[0].summary.as_deref(), Some("quota"));
        assert_eq!(book.list()[0].status, TaskStatus::Failed);
    }
}
