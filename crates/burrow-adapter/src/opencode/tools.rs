//! OpenCode's tool calls in the names and fields the rest of Burrow reads
//! (Copilot's: `bash` with `command`, `view`/`edit`/`create` with `path`,
//! `grep` with `pattern`, ...), so summaries, file links and permission
//! cards show what they do.
//!
//! OpenCode 2.x names them `shell`, `read`, `edit`, `write`, `apply_patch`,
//! `grep`, `glob`, `webfetch`, `websearch`, `task`/`subagent`, `todowrite`,
//! `skill`, and MCP tools `<server>_<tool>`. Older sessions have `bash`
//! and `filePath` where newer ones have `shell` and `path`. The original
//! fields are kept beside the added ones.

use serde_json::{Map, Value};

/// The first non-empty string field of `input` among `keys`.
fn first<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

/// The files an OpenCode/Codex style patch (`*** Update File: path`)
/// changes.
pub fn patch_files(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|l| {
            ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
                .iter()
                .find_map(|p| l.strip_prefix(p))
        })
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Burrow's name and input for OpenCode tool `name` called with `args`.
pub fn normalize(name: &str, args: &Value) -> (String, Value) {
    let args = match args {
        Value::Object(_) => args.clone(),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| serde_json::json!({ "input": s })),
        _ => Value::Object(Map::new()),
    };
    let mut out = args.as_object().cloned().unwrap_or_default();
    let mut add = |k: &str, v: Option<&str>| {
        if let Some(v) = v
            && !out.contains_key(k)
        {
            out.insert(k.to_string(), Value::String(v.to_string()));
        }
    };
    let path = first(&args, &["path", "filePath", "file_path"]);
    let burrow_name = match name {
        "shell" | "bash" => {
            add("command", first(&args, &["command", "cmd"]));
            add("cwd", first(&args, &["workdir", "cwd"]));
            "bash"
        }
        "read" => {
            add("path", path);
            "view"
        }
        "edit" | "multiedit" => {
            add("path", path);
            "edit"
        }
        "write" => {
            add("path", path);
            "create"
        }
        "apply_patch" | "patch" => {
            let files = first(&args, &["patchText", "patch", "input"])
                .map(patch_files)
                .unwrap_or_default();
            if let Some(f) = files.first() {
                add("path", Some(f));
            }
            if !files.is_empty() && !out.contains_key("files") {
                out.insert(
                    "files".into(),
                    Value::Array(files.into_iter().map(Value::String).collect()),
                );
            }
            "apply_patch"
        }
        "grep" => "grep",
        "glob" => "glob",
        "list" | "ls" => {
            add("path", path);
            "view"
        }
        // Already AskUserQuestion's shape: `{questions: [{header, question,
        // options: [{label, description}], multiple?}]}`.
        "question" => "AskUserQuestion",
        "webfetch" => "web_fetch",
        "websearch" => "web_search",
        "task" | "subagent" => {
            add(
                "description",
                first(&args, &["description", "prompt", "agent", "subagent_type"]),
            );
            "task"
        }
        "todowrite" | "todoread" => "TodoWrite",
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
        let (n, i) = normalize("shell", &json!({"command": "ls -la", "workdir": "/p"}));
        assert_eq!(n, "bash");
        assert_eq!(
            (i["command"].as_str(), i["cwd"].as_str()),
            (Some("ls -la"), Some("/p"))
        );
        let (n, i) = normalize("read", &json!({"filePath": "/a/b.rs"}));
        assert_eq!((n.as_str(), i["path"].as_str()), ("view", Some("/a/b.rs")));
        let (n, i) = normalize("write", &json!({"path": "/x", "content": "y"}));
        assert_eq!((n.as_str(), i["path"].as_str()), ("create", Some("/x")));
        let patch = "*** Begin Patch\n*** Update File: /r/a.rs\n@@\n-x\n+y\n*** Add File: /r/b.rs\n+z\n*** End Patch";
        let (n, i) = normalize("apply_patch", &json!({"patchText": patch}));
        assert_eq!(n, "apply_patch");
        assert_eq!(i["files"], json!(["/r/a.rs", "/r/b.rs"]));
        let (n, i) = normalize(
            "subagent",
            &json!({"agent": "explore", "description": "Find it"}),
        );
        assert_eq!(
            (n.as_str(), i["description"].as_str()),
            ("task", Some("Find it"))
        );
        let (n, i) = normalize(
            "question",
            &json!({"questions": [{"header": "Colour", "question": "Which colour?", "options": [{"label": "Red", "description": "Warm"}]}]}),
        );
        assert_eq!(
            (
                n.as_str(),
                crate::tool_summary::summarize_tool_input(&n, &i)
            ),
            (
                "AskUserQuestion",
                "AskUserQuestion: Which colour?".to_string()
            )
        );
        let (n, _) = normalize("kagi_kagi_search", &json!({"query": "q"}));
        assert_eq!(n, "kagi_kagi_search");
    }
}
