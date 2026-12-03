//! One-line summaries of tool calls for the transcript and permission prompts.

use serde_json::Value;

pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// "Bash: ls -la", "Read: /path", "WebFetch: https://..." — the most telling
/// input field for well-known tools, else the first string field.
pub fn summarize_tool_input(name: &str, input: &Value) -> String {
    match tool_detail(name, input) {
        Some(d) => {
            let one_line = d.lines().next().unwrap_or("").trim();
            truncate_chars(&format!("{name}: {one_line}"), 160)
        }
        None => name.to_string(),
    }
}

/// The whole input field [`summarize_tool_input`] shows a line of, when
/// that line leaves part of it out (a long or multi-line command).
pub fn full_tool_detail(name: &str, input: &Value) -> Option<String> {
    let d = tool_detail(name, input)?;
    let d = d.trim();
    let shown = summarize_tool_input(name, input);
    (d.contains('\n') || shown != format!("{name}: {d}")).then(|| d.to_string())
}

fn tool_detail(name: &str, input: &Value) -> Option<String> {
    let key = match name {
        "Bash" | "BashOutput" => "command",
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => "file_path",
        "Grep" | "Glob" => "pattern",
        "WebFetch" => "url",
        "WebSearch" => "query",
        "Task" | "Agent" => "description",
        "TodoWrite" => "",
        // GitHub Copilot CLI's own tools.
        "bash" | "powershell" | "write_bash" => "command",
        "view" | "edit" | "create" | "str_replace_editor" | "str_replace" | "insert" => "path",
        "grep" | "glob" | "rg" => "pattern",
        "web_fetch" | "fetch" => "url",
        "web_search" => "query",
        "task" => "description",
        _ => "",
    };
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            if name == "AskUserQuestion" {
                return input
                    .pointer("/questions/0/question")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            input
                .as_object()
                .and_then(|o| o.values().find_map(|v| v.as_str().map(str::to_string)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summaries() {
        assert_eq!(
            summarize_tool_input("Bash", &json!({"command": "ls\nrm -rf /"})),
            "Bash: ls"
        );
        assert_eq!(
            summarize_tool_input("Read", &json!({"file_path": "/a"})),
            "Read: /a"
        );
        assert_eq!(
            summarize_tool_input("mcp__x__y", &json!({"q": "hi"})),
            "mcp__x__y: hi"
        );
        assert_eq!(
            summarize_tool_input("TodoWrite", &json!({"todos": []})),
            "TodoWrite"
        );
        assert_eq!(truncate_chars("héllo", 3), "hé…");
        assert_eq!(
            full_tool_detail("Bash", &json!({"command": "ls\nrm -rf /"})).as_deref(),
            Some("ls\nrm -rf /")
        );
        let long = "x".repeat(200);
        assert_eq!(
            full_tool_detail("bash", &json!({"command": long})),
            Some(long)
        );
        assert_eq!(full_tool_detail("Bash", &json!({"command": "ls"})), None);
    }
}
