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
    let detail = input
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
        });
    match detail {
        Some(d) => {
            let one_line = d.lines().next().unwrap_or("").trim();
            truncate_chars(&format!("{name}: {one_line}"), 160)
        }
        None => name.to_string(),
    }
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
    }
}
