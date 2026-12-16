//! What a tool call touches: the files it reads or changes and the folder
//! it runs in. Every agent's calls say so (under its own names), which is
//! how Burrow knows where an agent works without asking it to report it.

use serde_json::Value;

/// See the module docs. Paths are as the agent wrote them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Touch {
    /// The files it reads, or changes with `edit`.
    pub files: Vec<String>,
    pub edit: bool,
    /// The line it reads from, 1-based.
    pub line: Option<u32>,
    /// The folder the agent is in, as its own records say.
    pub dir: Option<String>,
    /// The folder the command itself goes to first (`cd /a && …`), for
    /// agents that don't record one.
    pub cd: Option<String>,
}

impl Touch {
    /// What calling `name` with `input` touches; `None` for nothing known.
    pub fn of(name: &str, input: &Value) -> Option<Touch> {
        let str_of = |k: &str| {
            input
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let file = |k: &str| str_of(k).map(local_path).into_iter().collect();
        let t = match name {
            // Claude Code.
            "Read" => Touch {
                files: file("file_path"),
                line: num(input.get("offset")),
                ..Default::default()
            },
            "Edit" | "Write" | "MultiEdit" => Touch {
                files: file("file_path"),
                edit: true,
                ..Default::default()
            },
            "NotebookEdit" => Touch {
                files: file("notebook_path"),
                edit: true,
                ..Default::default()
            },
            // Copilot (and Antigravity, in its names); Codex's images.
            "view" | "view_image" => Touch {
                files: file("path"),
                line: num(input.pointer("/view_range/0")),
                ..Default::default()
            },
            "str_replace_editor" if str_of("command") == Some("view") => Touch {
                files: file("path"),
                line: num(input.pointer("/view_range/0")),
                ..Default::default()
            },
            "edit" | "create" | "str_replace" | "insert" | "str_replace_editor" => Touch {
                files: file("path"),
                edit: true,
                ..Default::default()
            },
            // Codex: the changed paths, or the patch itself.
            "apply_patch" => Touch {
                files: match input.get("files").and_then(Value::as_array) {
                    Some(f) => f.iter().filter_map(Value::as_str).map(local_path).collect(),
                    None => str_of("input")
                        .or_else(|| str_of("patch"))
                        .or_else(|| input.as_str())
                        .map(patch_files)
                        .unwrap_or_default(),
                },
                edit: true,
                ..Default::default()
            },
            "Bash" | "bash" | "shell" | "shell_command" | "exec_command" => Touch {
                dir: ["cwd", "workdir"]
                    .iter()
                    .find_map(|k| str_of(k))
                    .map(local_path),
                cd: str_of("command")
                    .or_else(|| str_of("cmd"))
                    .and_then(leading_cd),
                ..Default::default()
            },
            _ => return None,
        };
        (t != Touch::default() && !(t.edit && t.files.is_empty())).then_some(t)
    }
}

/// The line a unified diff (or `diff --git` output) first changes in the
/// new file.
pub fn first_changed_line(diff: &str) -> Option<u32> {
    let mut lines = diff.lines();
    let head = lines.by_ref().find(|l| l.starts_with("@@ "))?;
    let new = head.split_whitespace().find_map(|w| w.strip_prefix('+'))?;
    let start: u32 = new.split(',').next()?.parse().ok()?;
    // A hunk without changes (a file viewed, not edited) has none.
    let context = lines.position(|l| l.starts_with(['+', '-']))? as u32;
    Some((start + context).max(1))
}

fn num(v: Option<&Value>) -> Option<u32> {
    let n = v?.as_u64()?;
    u32::try_from(n).ok().filter(|n| *n > 0)
}

/// A path as given, or a local `file://` URL's.
fn local_path(p: &str) -> String {
    p.strip_prefix("file://").unwrap_or(p).to_string()
}

/// The files of an `apply_patch` patch (`*** Update File: a/b.rs`).
fn patch_files(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|l| {
            ["*** Update File: ", "*** Add File: ", "*** Move to: "]
                .iter()
                .find_map(|p| l.strip_prefix(p))
        })
        .map(|p| p.trim().to_string())
        .collect()
}

/// The absolute (or `~`) folder a command starts by going to.
fn leading_cd(command: &str) -> Option<String> {
    let rest = command.trim_start().strip_prefix("cd ")?.trim_start();
    let dir: String = match rest.chars().next()? {
        q @ ('"' | '\'') => rest[1..].split(q).next()?.to_string(),
        _ => {
            let mut out = String::new();
            let mut chars = rest.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.extend(chars.next()),
                    c if c.is_whitespace() || matches!(c, ';' | '&' | '|') => break,
                    c => out.push(c),
                }
            }
            out
        }
    };
    let known = dir.starts_with('/') || dir == "~" || dir.starts_with("~/");
    (known && !dir.contains(['$', '`', '*'])).then_some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn files(name: &str, input: Value) -> (Vec<String>, bool, Option<u32>) {
        let t = Touch::of(name, &input).unwrap();
        (t.files, t.edit, t.line)
    }

    #[test]
    fn every_agents_file_tools() {
        let f = |p: &str, edit, line| (vec![p.to_string()], edit, line);
        for (got, want) in [
            (
                files("Read", json!({"file_path": "/a.rs", "offset": 40})),
                f("/a.rs", false, Some(40)),
            ),
            (
                files("Edit", json!({"file_path": "/a.rs", "old_string": "x"})),
                f("/a.rs", true, None),
            ),
            (
                files("view", json!({"path": "/b", "view_range": [12, 30]})),
                f("/b", false, Some(12)),
            ),
            (
                files("create", json!({"path": "/b", "file_text": "x"})),
                f("/b", true, None),
            ),
            (
                files("apply_patch", json!({"path": "/c", "files": ["/c"]})),
                f("/c", true, None),
            ),
            (
                files(
                    "apply_patch",
                    json!({"input": "*** Begin Patch\n*** Update File: src/a.rs\n@@\n"}),
                ),
                f("src/a.rs", true, None),
            ),
        ] {
            assert_eq!(got, want);
        }
        assert_eq!(Touch::of("WebSearch", &json!({"query": "/a"})), None);
        assert_eq!(Touch::of("Edit", &json!({})), None);
        assert_eq!(Touch::of("bash", &json!({"command": "ls"})), None);
    }

    #[test]
    fn folders_of_commands() {
        let shell = |v| Touch::of("shell", &v).unwrap();
        assert_eq!(
            shell(json!({"command": "ls", "cwd": "file:///w/p"}))
                .dir
                .as_deref(),
            Some("/w/p")
        );
        let cd = |c: &str| leading_cd(c);
        assert_eq!(cd("cd /a/b && ls").as_deref(), Some("/a/b"));
        assert_eq!(cd("cd '/a b'; ls").as_deref(), Some("/a b"));
        assert_eq!(cd("cd /a\\ b\nls").as_deref(), Some("/a b"));
        assert_eq!(cd("cd ~/x").as_deref(), Some("~/x"));
        assert_eq!(cd("cd sub && ls"), None);
        assert_eq!(cd("cd $DIR && ls"), None);
        assert_eq!(cd("cdrecord /a"), None);
        assert_eq!(cd("cd "), None);
    }

    #[test]
    fn where_a_diff_changes() {
        let d = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -8,3 +8,5 @@ fn f()\n \n \n-a\n+b\n";
        assert_eq!(first_changed_line(d), Some(10));
        assert_eq!(first_changed_line("@@ -0,0 +1 @@\n+a"), Some(1));
        assert_eq!(first_changed_line("@@ -1,2 +1,2 @@\n a\n b\n"), None);
        assert_eq!(first_changed_line("no diff"), None);
    }
}
