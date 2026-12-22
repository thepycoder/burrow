//! Antigravity's tool calls in the names and fields the rest of Burrow
//! reads (Copilot's: `bash` with `command`, `view`/`edit`/`create` with
//! `path`, ...), so summaries and permission cards show what they ask.
//!
//! The harness names its arguments its own way, and differently while a
//! call waits for approval (`CommandLine`, `TargetFile`, `AbsolutePath`) and
//! once it runs or is saved (`command_line`, `file_path`, `absolute_path`).
//! Both are read; the original fields are kept beside the added ones.

use serde_json::{Map, Value};

/// The first string field of `input` among `keys`.
fn first<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

/// A call's arguments as an object: the model writes them as JSON text in
/// replayed history.
pub fn args_object(input: &Value) -> Value {
    match input {
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| serde_json::json!({ "input": s })),
        Value::Object(_) => input.clone(),
        Value::Null => Value::Object(Map::new()),
        other => serde_json::json!({ "input": other }),
    }
}

/// A question list (`ask_question`) in the shape Burrow's `AskUserQuestion`
/// card and summaries read: `{question, header?, options: [{label,
/// description}], multiSelect}`.
fn normalize_questions(raw: &Value) -> Option<Value> {
    let parsed;
    let list = match raw {
        Value::Array(a) => a,
        Value::String(s) => {
            parsed = serde_json::from_str::<Value>(s).ok()?;
            parsed.as_array()?
        }
        _ => return None,
    };
    let qs: Vec<Value> = list
        .iter()
        .filter_map(|q| {
            let q = q.as_object()?;
            let question = q.get("question").and_then(Value::as_str)?;
            let multi = q
                .get("multiSelect")
                .or_else(|| q.get("is_multi_select"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let options: Vec<Value> = q
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|o| match o {
                    Value::String(s) => Some(serde_json::json!({ "label": s, "description": "" })),
                    Value::Object(m) => {
                        let label = m
                            .get("label")
                            .or_else(|| m.get("text"))
                            .or_else(|| m.get("title"))
                            .and_then(Value::as_str)?;
                        let desc = m.get("description").and_then(Value::as_str).unwrap_or("");
                        Some(serde_json::json!({ "label": label, "description": desc }))
                    }
                    _ => None,
                })
                .collect();
            let mut item = serde_json::json!({
                "question": question,
                "options": options,
                "multiSelect": multi,
            });
            if let Some(h) = q
                .get("header")
                .and_then(Value::as_str)
                .filter(|h| !h.is_empty())
            {
                item["header"] = Value::String(h.to_string());
            }
            Some(item)
        })
        .collect();
    Some(Value::Array(qs))
}

/// Burrow's name and input for Antigravity tool `name` called with `args`.
pub fn normalize(name: &str, args: &Value) -> (String, Value) {
    let args = args_object(args);
    let mut out = args.as_object().cloned().unwrap_or_default();
    let mut add = |k: &str, v: Option<&str>| {
        if let Some(v) = v
            && !out.contains_key(k)
        {
            out.insert(k.to_string(), Value::String(v.to_string()));
        }
    };
    let path_keys = [
        "TargetFile",
        "target_file",
        "AbsolutePath",
        "absolute_path",
        "Path",
        "path",
        "file_path",
        "FilePath",
    ];
    let burrow_name = match name {
        "run_command" => {
            add(
                "command",
                first(
                    &args,
                    &["CommandLine", "command_line", "Command", "command"],
                ),
            );
            add("cwd", first(&args, &["Cwd", "working_dir", "cwd"]));
            "bash"
        }
        "view_file" | "read_file" | "view_file_outline" | "view_code_item" => {
            add("path", first(&args, &path_keys));
            "view"
        }
        "edit_file" | "replace_file_content" | "multi_replace_file_content" => {
            add("path", first(&args, &path_keys));
            "edit"
        }
        "write_file" | "create_file" | "write_to_file" => {
            add("path", first(&args, &path_keys));
            "create"
        }
        "grep_search" | "find_by_name" | "codebase_search" => {
            add(
                "pattern",
                first(&args, &["Query", "Pattern", "query", "pattern"]),
            );
            add(
                "path",
                first(
                    &args,
                    &["SearchPath", "SearchDirectory", "path", "search_path"],
                ),
            );
            "grep"
        }
        "list_dir" => {
            add(
                "path",
                first(&args, &["DirectoryPath", "directory_path", "path"]),
            );
            "view"
        }
        "read_url_content" | "fetch_url" => {
            add("url", first(&args, &["Url", "url"]));
            "web_fetch"
        }
        "search_web" => {
            add("query", first(&args, &["query", "Query"]));
            "web_search"
        }
        "invoke_subagent" => {
            add(
                "description",
                first(&args, &["Role", "Prompt"]).or_else(|| {
                    args.pointer("/Subagents/0/Role")
                        .or_else(|| args.pointer("/Subagents/0/Prompt"))
                        .and_then(Value::as_str)
                }),
            );
            "task"
        }
        "ask_question" => {
            if let Some(qs) = args.get("questions").and_then(normalize_questions) {
                out.insert("questions".to_string(), qs);
            }
            "AskUserQuestion"
        }
        other => other,
    };
    (burrow_name.to_string(), Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_and_fields_follow_burrows() {
        let (n, i) = normalize(
            "run_command",
            &json!({"CommandLine": "ls -la", "Cwd": "/p"}),
        );
        assert_eq!(n, "bash");
        assert_eq!(i["command"], "ls -la");
        assert_eq!(i["CommandLine"], "ls -la");
        assert_eq!(i["cwd"], "/p");
        let (n, i) = normalize("read_file", &json!({"Path": "/a/b.rs"}));
        assert_eq!((n.as_str(), i["path"].as_str()), ("view", Some("/a/b.rs")));
        let (n, i) = normalize("edit_file", &json!("{\"TargetFile\": \"/x\"}"));
        assert_eq!((n.as_str(), i["path"].as_str()), ("edit", Some("/x")));
        let (n, _) = normalize("mcp_burrow_burrow_tree", &json!({}));
        assert_eq!(n, "mcp_burrow_burrow_tree");
        let (n, i) = normalize(
            "invoke_subagent",
            &json!({"Subagents": [{"Role": "Reviewer"}]}),
        );
        assert_eq!(
            (n.as_str(), i["description"].as_str()),
            ("task", Some("Reviewer"))
        );
        let (n, i) = normalize(
            "ask_question",
            &json!({
                "questions": [{
                    "question": "Which colour?",
                    "options": ["Blue", "Green"],
                    "is_multi_select": true,
                }]
            }),
        );
        assert_eq!(n, "AskUserQuestion");
        assert_eq!(i["questions"][0]["question"], "Which colour?");
        assert_eq!(i["questions"][0]["multiSelect"], true);
        assert_eq!(i["questions"][0]["options"][0]["label"], "Blue");
    }
}
