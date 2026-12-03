//! Open in editor (REVIEW-SPEC §9.1, R14). Client-side config, since the
//! editor runs where the window runs: `~/.config/burrow-ui/config.toml`
//!
//! ```toml
//! [review.editor]
//! local  = "code --goto {path}:{line}"
//! remote = "code --remote ssh-remote+{ssh_host} --goto {path}:{line}"
//! # ssh_host = "me@devbox"   # overrides the host taken from --addr
//! ```
//!
//! The template is split into arguments first and the placeholders filled
//! in each, so a path never passes through a shell.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorConfig {
    pub local: String,
    pub remote: String,
    pub ssh_host: Option<String>,
}

impl Default for EditorConfig {
    fn default() -> Self {
        EditorConfig {
            local: "code --goto {path}:{line}".into(),
            remote: "code --remote ssh-remote+{ssh_host} --goto {path}:{line}".into(),
            ssh_host: None,
        }
    }
}

impl EditorConfig {
    /// The config file's `[review.editor]` table over the defaults.
    pub fn parse(toml: &str) -> EditorConfig {
        let mut c = EditorConfig::default();
        let mut in_table = false;
        for line in toml.lines() {
            let l = line.trim();
            if l.starts_with('[') {
                in_table =
                    l.trim_start_matches('[').trim_end_matches(']').trim() == "review.editor";
                continue;
            }
            if !in_table || l.starts_with('#') {
                continue;
            }
            let Some((k, v)) = l.split_once('=') else {
                continue;
            };
            let Some(v) = string_value(v.trim()) else {
                continue;
            };
            match k.trim() {
                "local" => c.local = v,
                "remote" => c.remote = v,
                "ssh_host" => c.ssh_host = Some(v).filter(|s| !s.is_empty()),
                _ => {}
            }
        }
        c
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn load() -> EditorConfig {
        dirs::config_dir()
            .map(|d| d.join("burrow-ui").join("config.toml"))
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| EditorConfig::parse(&s))
            .unwrap_or_default()
    }

    #[cfg(target_arch = "wasm32")]
    pub fn load() -> EditorConfig {
        EditorConfig::default()
    }

    /// The command for `path` (absolute, on the daemon's machine) at
    /// `line`; `ssh_host` set means the daemon is on another machine.
    pub fn command(&self, path: &str, line: Option<u32>, ssh_host: Option<&str>) -> Vec<String> {
        let (template, host) = match ssh_host {
            Some(h) => (&self.remote, self.ssh_host.as_deref().unwrap_or(h)),
            None => (&self.local, ""),
        };
        fill(template, path, line, host)
    }
}

/// A TOML basic ("…", with `\"` and `\\`) or literal ('…') string, ignoring
/// a trailing comment.
fn string_value(v: &str) -> Option<String> {
    let mut chars = v.chars();
    match chars.next()? {
        '\'' => v[1..].split_once('\'').map(|(s, _)| s.to_string()),
        '"' => {
            let mut out = String::new();
            let mut esc = false;
            for c in chars {
                match (esc, c) {
                    (true, 'n') => {
                        out.push('\n');
                        esc = false
                    }
                    (true, c) => {
                        out.push(c);
                        esc = false
                    }
                    (false, '\\') => esc = true,
                    (false, '"') => return Some(out),
                    (false, c) => out.push(c),
                }
            }
            None
        }
        _ => None,
    }
}

/// Splits `template` into arguments (whitespace, with "…" or '…' quoting)
/// and fills each one's placeholders. Without a line, `{line}` goes with
/// the `:` before it.
pub fn fill(template: &str, path: &str, line: Option<u32>, ssh_host: &str) -> Vec<String> {
    split(template)
        .into_iter()
        .map(|a| {
            let a = match line {
                Some(n) => a.replace("{line}", &n.to_string()),
                None => a.replace(":{line}", "").replace("{line}", ""),
            };
            a.replace("{ssh_host}", ssh_host).replace("{path}", path)
        })
        .filter(|a| !a.is_empty())
        .collect()
}

fn split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                any = true;
            }
            None if c.is_whitespace() => {
                if !cur.is_empty() || any {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() || any {
        out.push(cur);
    }
    out
}

/// Starts the editor, detached. The error says what didn't start.
#[cfg(not(target_arch = "wasm32"))]
pub fn spawn(argv: &[String]) -> Result<(), String> {
    let (prog, args) = argv.split_first().ok_or("the editor command is empty")?;
    std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("{prog}: {e}"))
}

#[cfg(target_arch = "wasm32")]
pub fn spawn(_argv: &[String]) -> Result<(), String> {
    Err("Open in editor needs the desktop app".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates() {
        let c = EditorConfig::default();
        assert_eq!(
            c.command("/r/a b.rs", Some(4), None),
            ["code", "--goto", "/r/a b.rs:4"]
        );
        assert_eq!(
            c.command("/r/a.rs", None, None),
            ["code", "--goto", "/r/a.rs"]
        );
        assert_eq!(
            c.command("/r/a.rs", Some(2), Some("box")),
            ["code", "--remote", "ssh-remote+box", "--goto", "/r/a.rs:2"]
        );
    }

    #[test]
    fn config() {
        let c = EditorConfig::parse(
            "token = \"x\"\n[review.editor]\nlocal = \"zed '{path}:{line}'\" # mine\nssh_host = 'me@h'\n[other]\nlocal = \"no\"\n",
        );
        assert_eq!(c.local, "zed '{path}:{line}'");
        assert_eq!(c.ssh_host.as_deref(), Some("me@h"));
        assert_eq!(c.command("/x y", None, None), ["zed", "/x y"]);
        assert_eq!(
            c.command("/p", Some(1), Some("ignored"))[2],
            "ssh-remote+me@h"
        );
    }
}
