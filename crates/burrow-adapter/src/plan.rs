//! Agents' plans (their to-do lists) → [`PlanStep`]s for
//! [`AgentEvent::Plan`](crate::AgentEvent::Plan) and
//! [`ParsedSession::plan`](crate::ParsedSession::plan).
//!
//! Each agent keeps one its own way: Claude Code's `TodoWrite` (whole
//! list) or `TaskCreate` / `TaskUpdate` (one task per call, see
//! [`crate::claude::plan`]); Codex's `update_plan` (`turn/plan/updated`
//! live); Antigravity's `update_steps`; OpenCode's `todowrite`; Copilot's
//! `todos` table; and ACP's `plan` session update for agents that send it.

use burrow_protocol::{PlanStatus, PlanStep};
use serde_json::Value;

/// An agent's word for a step's state. `None`: the step is no longer part
/// of the plan (cancelled, deleted) and is left out.
pub fn status(s: &str) -> Option<PlanStatus> {
    Some(match s {
        "in_progress" | "inProgress" | "in-progress" | "running" | "active" => {
            PlanStatus::InProgress
        }
        "completed" | "complete" | "done" | "finished" => PlanStatus::Completed,
        "cancelled" | "canceled" | "deleted" | "removed" | "skipped" => return None,
        // pending, blocked, anything new.
        _ => PlanStatus::Pending,
    })
}

/// Steps from a list of objects: the text under `text_key`, the state under
/// `status_key` and the running form under `active_key`. Items without
/// text, and dropped ones, are skipped.
fn steps(
    items: Option<&Value>,
    text_key: &str,
    status_key: &str,
    active_key: &str,
) -> Vec<PlanStep> {
    let Some(items) = items.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|it| {
            let text = it.get(text_key)?.as_str()?.trim();
            if text.is_empty() {
                return None;
            }
            let status = status(it.get(status_key).and_then(Value::as_str).unwrap_or(""))?;
            Some(PlanStep {
                text: text.to_string(),
                status,
                active: it
                    .get(active_key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|a| !a.is_empty())
                    .map(str::to_string),
            })
        })
        .collect()
}

/// ACP's `session/update` with `sessionUpdate: "plan"`:
/// `entries: [{content, priority, status}]`, the whole plan each time.
pub fn acp(update: &Value) -> Vec<PlanStep> {
    steps(update.get("entries"), "content", "status", "activeForm")
}

/// Codex's `turn/plan/updated` params, or an `update_plan` call's
/// arguments: `plan: [{step, status}]`.
pub fn codex(v: &Value) -> Vec<PlanStep> {
    steps(v.get("plan"), "step", "status", "activeForm")
}

/// A to-do list as Claude Code's `TodoWrite` and OpenCode's `todowrite`
/// take it: `todos: [{content, status, activeForm?, priority?}]`.
pub fn todos(input: &Value) -> Vec<PlanStep> {
    steps(input.get("todos"), "content", "status", "activeForm")
}

/// Antigravity's `update_steps` arguments: `steps: [{title, status}]`.
pub fn antigravity(args: &Value) -> Vec<PlanStep> {
    steps(args.get("steps"), "title", "status", "activeForm")
}

/// A call of a tool that sets the whole plan, by the tool's name: the plan
/// it sets. `None` for every other tool, and for a call whose input has no
/// list (yet: ACP agents may announce a call before its input).
pub fn from_tool(name: &str, input: &Value) -> Option<Vec<PlanStep>> {
    let (key, parse): (&str, fn(&Value) -> Vec<PlanStep>) = match name {
        "TodoWrite" | "todowrite" | "todo_write" => ("todos", todos),
        "update_steps" => ("steps", antigravity),
        "update_plan" => ("plan", codex),
        _ => return None,
    };
    input.get(key)?.as_array()?;
    Some(parse(input))
}

/// An ACP `tool_call` or `tool_call_update` of a plan tool (`name`, as the
/// agent's `tool_call` named it): the plan its input sets.
pub fn acp_tool_call(name: &str, u: &Value) -> Option<Vec<PlanStep>> {
    let input = u
        .get("rawInput")
        .filter(|i| i.as_object().is_some_and(|o| !o.is_empty()))
        .or_else(|| u.get("args"))?;
    from_tool(name, input)
}

/// The plan in a Codex code-mode `exec` call (JavaScript), the last
/// `tools.update_plan({plan: [{step: "…", status: "…"}, …]})` in it. Codex
/// 0.179's rollout keeps only this code, not the plan it set. The object is
/// JavaScript, not JSON (bare keys, either quote), so it is scanned for
/// `step` and `status` pairs rather than parsed. `None` when the code
/// doesn't call `update_plan`.
pub fn codex_exec(code: &str) -> Option<Vec<PlanStep>> {
    let at = code.rfind("update_plan(")?;
    let rest = &code[at + "update_plan(".len()..];
    // The call's argument: up to its closing parenthesis outside strings.
    let arg = js_call_argument(rest);
    let mut out = Vec::new();
    let mut s = arg;
    while let Some(i) = find_key(s, "step") {
        s = &s[i..];
        let Some((text, after)) = js_string_value(s) else {
            break;
        };
        s = after;
        // Its status: the next `status` key before the next `step`.
        let next_step = find_key(s, "step").unwrap_or(s.len());
        let status_word = find_key(&s[..next_step], "status")
            .and_then(|j| js_string_value(&s[j..]))
            .map(|(v, _)| v)
            .unwrap_or_default();
        if let Some(status) = status(&status_word)
            && !text.trim().is_empty()
        {
            out.push(PlanStep {
                text: text.trim().to_string(),
                status,
                active: None,
            });
        }
    }
    Some(out)
}

/// `s` up to the `)` closing the call it starts in (strings skipped).
fn js_call_argument(s: &str) -> &str {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' | '`' => quote = Some(c),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                if depth == 0 {
                    return &s[..i];
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    s
}

/// Where the value of key `key` starts in `s` (`step:`, `"step":`), just
/// past the colon. A key is a whole word.
fn find_key(s: &str, key: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut from = 0;
    while let Some(i) = s[from..].find(key).map(|i| i + from) {
        let before = i.checked_sub(1).map(|j| bytes[j]);
        let word_start = !before.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
        let mut j = i + key.len();
        if bytes.get(j).is_some_and(|b| *b == b'"' || *b == b'\'') {
            j += 1;
        }
        while bytes.get(j).is_some_and(u8::is_ascii_whitespace) {
            j += 1;
        }
        if word_start && bytes.get(j) == Some(&b':') {
            return Some(j + 1);
        }
        from = i + key.len();
    }
    None
}

/// A quoted string at the start of `s` (after blanks): its value and what
/// follows it.
fn js_string_value(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    let q = s.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let mut out = String::new();
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(1) {
        if escaped {
            out.push(match c {
                'n' => '\n',
                't' => '\t',
                other => other,
            });
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == q {
            return Some((out, &s[i + c.len_utf8()..]));
        } else {
            out.push(c);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn texts(p: &[PlanStep]) -> Vec<(&str, PlanStatus)> {
        p.iter().map(|s| (s.text.as_str(), s.status)).collect()
    }

    #[test]
    fn acp_plan_entries() {
        // The ACP spec's shape.
        let u = json!({"sessionUpdate": "plan", "entries": [
            {"content": "Read the code", "priority": "high", "status": "completed"},
            {"content": "Fix it", "priority": "medium", "status": "in_progress"},
            {"content": "", "priority": "low", "status": "pending"},
            {"content": "Test", "priority": "low", "status": "pending"},
        ]});
        assert_eq!(
            texts(&acp(&u)),
            [
                ("Read the code", PlanStatus::Completed),
                ("Fix it", PlanStatus::InProgress),
                ("Test", PlanStatus::Pending)
            ]
        );
    }

    #[test]
    fn codex_plan_update() {
        // Codex 0.179's `turn/plan/updated`, as sent.
        let p = json!({"threadId": "T", "turnId": "U", "explanation": null, "plan": [
            {"step": "Say hello", "status": "completed"},
            {"step": "Say bye", "status": "inProgress"},
            {"step": "Wave", "status": "pending"}]});
        assert_eq!(
            texts(&codex(&p)),
            [
                ("Say hello", PlanStatus::Completed),
                ("Say bye", PlanStatus::InProgress),
                ("Wave", PlanStatus::Pending)
            ]
        );
    }

    #[test]
    fn whole_list_tools() {
        let todo = json!({"todos": [
            {"content": "Run tests", "status": "in_progress", "activeForm": "Running tests"},
            {"content": "Drop the table", "status": "cancelled", "priority": "low"}]});
        let p = from_tool("TodoWrite", &todo).unwrap();
        assert_eq!(texts(&p), [("Run tests", PlanStatus::InProgress)]);
        assert_eq!(p[0].active.as_deref(), Some("Running tests"));
        assert_eq!(from_tool("todowrite", &todo).unwrap().len(), 1);
        // Antigravity 1.6.1's `update_steps`, as called.
        let steps = json!({"steps": [{"status": "done", "title": "Survey"},
            {"status": "in_progress", "title": "Build"}, {"status": "pending", "title": "Verify"}]});
        assert_eq!(
            texts(&from_tool("update_steps", &steps).unwrap()),
            [
                ("Survey", PlanStatus::Completed),
                ("Build", PlanStatus::InProgress),
                ("Verify", PlanStatus::Pending)
            ]
        );
        assert!(from_tool("Bash", &json!({})).is_none());
        // Announced before its input.
        assert!(from_tool("todowrite", &json!({})).is_none());
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "c", "name": "update_steps",
            "args": {"steps": [{"status": "pending", "title": "A"}]}, "rawInput": {}});
        assert_eq!(acp_tool_call("update_steps", &call).unwrap().len(), 1);
    }

    #[test]
    fn codex_exec_code() {
        // Codex 0.179 code mode, as its rollout keeps the call.
        let code = "const r = await tools.update_plan({plan:[\n  {step:\"Say hello\",status:\"completed\"},\n  {step:\"Say \\\"bye\\\"\",status:\"in_progress\"},\n  {step:'Wave', status: 'pending'}\n]});\ntext(r);\n";
        assert_eq!(
            texts(&codex_exec(code).unwrap()),
            [
                ("Say hello", PlanStatus::Completed),
                ("Say \"bye\"", PlanStatus::InProgress),
                ("Wave", PlanStatus::Pending)
            ]
        );
        // JSON keys, and a second call: the last one counts.
        let code = r#"await tools.update_plan({"plan":[{"step":"A","status":"pending"}]});
await tools.update_plan({"plan":[{"step":"A","status":"completed"},{"step":"B","status":"pending"}]}); const steps = 3;"#;
        assert_eq!(
            texts(&codex_exec(code).unwrap()),
            [("A", PlanStatus::Completed), ("B", PlanStatus::Pending)]
        );
        assert!(codex_exec("text(ALL_TOOLS)").is_none());
    }
}
