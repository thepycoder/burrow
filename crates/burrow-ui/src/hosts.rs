//! Windows on remote hosts (`burrow-ui --remote <host>`, see the binary's
//! `remote` module for the SSH side): what the window shows while it gets
//! there, the hosts to offer (from `~/.ssh/config`), and attachments, which
//! go to a remote daemon as uploads since it can't read this machine's files.

use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

use base64::Engine;
use burrow_protocol::remote::{Backend, Report};
use burrow_protocol::{ClientMsg, ServerEvent};
use rune::Tx;

use crate::State;

/// The host a window is on, and how reaching it goes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RemoteHost {
    /// As given to `ssh` (an alias from `~/.ssh/config`, `user@host`, ...).
    pub host: String,
    /// What's happening while the window isn't connected (or what failed).
    pub note: String,
    pub failed: bool,
    /// The host's last report: its agents, sign-ins, daemon.
    pub report: Option<Report>,
}

/// A file on its way to the remote daemon.
#[derive(Debug, Clone)]
pub struct PendingUpload {
    pub name: String,
    /// Kept for the chip's thumbnail, for images.
    pub thumb: Option<Vec<u8>>,
}

impl State {
    pub fn remote_started(&mut self, host: &str, tx: &mut Tx) {
        self.remote = Some(RemoteHost {
            host: host.to_string(),
            note: format!("Connecting to {host}…"),
            ..Default::default()
        });
        self.status = String::new();
        self.title = format!("Burrow — {host}");
        tx.set_title(self.title.clone());
    }

    pub fn remote_progress(&mut self, note: String, failed: bool) {
        if let Some(r) = &mut self.remote {
            r.note = note;
            r.failed = failed;
        }
    }

    pub fn remote_ready(&mut self, host: &str, report: Report) {
        if let Some(r) = &mut self.remote {
            r.note = format!("Connected to {host}.");
            r.failed = false;
            r.report = Some(report);
        }
    }

    /// Opens a window on `host` (from the Remote overlay); `None`: this
    /// computer.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn connect_host(&mut self, host: Option<String>) {
        let host = host.map(|h| h.trim().to_string());
        if host.as_deref() == Some("") {
            return;
        }
        match open_window(host.as_deref()) {
            Ok(()) => {
                if let Some(h) = &host {
                    remember(h);
                }
                self.overlay = None;
                self.host_edit = rune::TextEdit::new("");
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Whether the daemon is on another machine (files go as uploads).
    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// Sends files picked on this machine to the remote daemon; each is
    /// attached once it's there (see [`Self::upload_reply`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn upload_files(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for p in paths {
            let name = p
                .file_name()
                .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
            match std::fs::read(&p) {
                Ok(bytes) => self.upload_bytes(name, bytes),
                Err(e) => self.error = Some(format!("Couldn't read {}: {e}", p.display())),
            }
        }
    }

    pub fn upload_bytes(&mut self, name: String, bytes: Vec<u8>) {
        if bytes.len() > burrow_protocol::MAX_UPLOAD_BYTES {
            self.error = Some(format!(
                "{name} is too big to send to {} ({} MB; the limit is {} MB).",
                self.remote.as_ref().map_or("the host", |r| r.host.as_str()),
                bytes.len() / (1024 * 1024),
                burrow_protocol::MAX_UPLOAD_BYTES / (1024 * 1024)
            ));
            return;
        }
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let thumb = burrow_protocol::image_type_of(&name).map(|_| bytes);
        let req = self.send(ClientMsg::Upload {
            name: name.clone(),
            data,
        });
        self.uploads.insert(req, PendingUpload { name, thumb });
    }

    /// An upload's answer: its file joins the attachments.
    pub fn upload_reply(&mut self, ev: &ServerEvent) {
        match ev {
            ServerEvent::Uploaded {
                req: Some(r), path, ..
            } => {
                if let Some(up) = self.uploads.remove(r) {
                    if let Some(bytes) = up.thumb {
                        self.images.attach_bytes(path, bytes);
                    }
                    self.add_attachments([path.clone()]);
                }
            }
            ServerEvent::Error {
                req: Some(r),
                message,
                ..
            } => {
                if let Some(up) = self.uploads.remove(r) {
                    self.error = Some(format!("Couldn't send {}: {message}", up.name));
                }
            }
            _ => {}
        }
    }

    /// The connection dropped: uploads in flight got no answer.
    pub fn uploads_lost(&mut self) {
        if !self.uploads.is_empty() {
            let names: Vec<String> = self.uploads.drain().map(|(_, u)| u.name).collect();
            self.error = Some(format!(
                "The connection dropped while sending {}; attach again.",
                names.join(", ")
            ));
        }
    }
}

/// A host with Claude Code signed in, Copilot signed out and no Codex
/// (the demo scenes).
pub fn demo() -> RemoteHost {
    let b = |name: &str, installed, version: Option<&str>, signed_in| Backend {
        name: name.into(),
        bin: name.into(),
        installed,
        version: version.map(String::from),
        signed_in,
        problems: Vec::new(),
    };
    RemoteHost {
        host: "gpu-box".into(),
        note: "Connected to gpu-box.".into(),
        failed: false,
        report: Some(Report {
            protocol: burrow_protocol::PROTOCOL_VERSION,
            listen: "127.0.0.1:7878".into(),
            token: String::new(),
            started: true,
            foreign: None,
            host: "gpu-box".into(),
            backends: vec![
                b("claude", true, Some("2.1.331 (Claude Code)"), Some(true)),
                b(
                    "copilot",
                    true,
                    Some("GitHub Copilot CLI 1.0.118."),
                    Some(false),
                ),
                b("codex", false, None, None),
            ],
        }),
    }
}

/// One line per agent CLI on the host, for the window while it connects
/// and when nothing is open: "Claude Code 2.1.3, signed in".
pub fn backend_lines(report: &Report) -> Vec<(String, bool)> {
    report.backends.iter().map(backend_line).collect()
}

fn backend_line(b: &Backend) -> (String, bool) {
    let label = burrow_protocol::backends::label(&b.name);
    if !b.installed {
        return (format!("{label}: not installed"), false);
    }
    let version = b
        .version
        .as_deref()
        .and_then(version_number)
        .unwrap_or("installed");
    match b.signed_in {
        Some(false) => (format!("{label}: {version}, not signed in"), false),
        _ if !b.problems.is_empty() => (format!("{label}: {}", b.problems.join(" ")), false),
        Some(true) => (format!("{label}: {version}, signed in"), true),
        None => (format!("{label}: {version}"), true),
    }
}

/// "GitHub Copilot CLI 1.0.118." → "1.0.118"; "2.1.3 (Claude Code)" →
/// "2.1.3": the label already names the product.
fn version_number(v: &str) -> Option<&str> {
    v.split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))
        .map(|w| w.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()))
}

/// Hosts named in `~/.ssh/config` (and the files it includes), without
/// patterns, in file order.
#[cfg(not(target_arch = "wasm32"))]
pub fn ssh_hosts() -> Vec<String> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    read_config(&home.join(".ssh/config"), &home, &mut out, 0);
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn read_config(path: &Path, home: &Path, out: &mut Vec<String>, depth: u8) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for (key, rest) in text.lines().filter_map(directive) {
        if key.eq_ignore_ascii_case("host") {
            for name in rest.split_whitespace() {
                let pattern = name.contains(['*', '?', '!']);
                if !pattern && !out.iter().any(|h| h == name) {
                    out.push(name.to_string());
                }
            }
        } else if key.eq_ignore_ascii_case("include") && depth < 4 {
            for inc in rest.split_whitespace() {
                for f in include_files(inc, home) {
                    read_config(&f, home, out, depth + 1);
                }
            }
        }
    }
}

/// `Key value` or `Key=value`, comments and blank lines skipped.
fn directive(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let split = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let (key, rest) = line.split_at(split);
    Some((
        key,
        rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=')
            .trim(),
    ))
}

/// An `Include`'s files: relative to `~/.ssh`, `~` expanded, and a `*` in
/// the file name matched against that folder.
#[cfg(not(target_arch = "wasm32"))]
fn include_files(inc: &str, home: &Path) -> Vec<PathBuf> {
    let p = if let Some(rest) = inc.strip_prefix("~/") {
        home.join(rest)
    } else if inc.starts_with('/') {
        PathBuf::from(inc)
    } else {
        home.join(".ssh").join(inc)
    };
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.contains('*') {
        return vec![p];
    }
    let (pre, post) = name.split_once('*').unwrap_or((&name, ""));
    let Some(dir) = p.parent() else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|f| {
            f.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(pre) && n.ends_with(post) && n.len() >= pre.len() + post.len()
            })
        })
        .collect();
    files.sort();
    files
}

/// Opens another window on `host` (D16: one daemon per window, many
/// windows), or on this computer's daemon for `None`.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_window(host: Option<&str>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = match host {
        Some(h) => {
            let mut c = std::process::Command::new(&exe);
            c.arg("--remote").arg(h);
            c
        }
        // The launcher starts the local daemon when it isn't running.
        None => match exe
            .parent()
            .map(|d| d.join("burrow"))
            .filter(|p| p.is_file())
        {
            Some(launcher) => std::process::Command::new(launcher),
            None => std::process::Command::new(&exe),
        },
    };
    cmd.stdin(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Couldn't open a window: {e}"))
}

/// The hosts offered in the picker: `~/.ssh/config`'s and the ones typed
/// before (most recent first), kept in `<data dir>/remote-hosts`.
#[cfg(not(target_arch = "wasm32"))]
pub fn known_hosts() -> Vec<String> {
    let mut hosts = recent_hosts();
    for h in ssh_hosts() {
        if !hosts.contains(&h) {
            hosts.push(h);
        }
    }
    hosts
}

#[cfg(not(target_arch = "wasm32"))]
fn recent_file() -> Option<PathBuf> {
    crate::uploads::data_dir().map(|d| d.join("remote-hosts"))
}

#[cfg(not(target_arch = "wasm32"))]
fn recent_hosts() -> Vec<String> {
    recent_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Remembers `host` as the most recent one.
#[cfg(not(target_arch = "wasm32"))]
pub fn remember(host: &str) {
    let Some(f) = recent_file() else { return };
    let mut hosts = recent_hosts();
    hosts.retain(|h| h != host);
    hosts.insert(0, host.to_string());
    hosts.truncate(20);
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(f, hosts.join("\n") + "\n");
}

/// Uploads waiting for an answer, by request.
pub type Uploads = HashMap<u64, PendingUpload>;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn reads_hosts_and_includes() {
        let dir = std::env::temp_dir().join(format!("burrow-ssh-{}", std::process::id()));
        let ssh = dir.join(".ssh");
        std::fs::create_dir_all(ssh.join("config.d")).unwrap();
        std::fs::write(
            ssh.join("config"),
            "# mine\nHost box gpu\n  HostName 10.0.0.1\nHost *.internal !bad\nInclude config.d/*\nhost=lab\n",
        )
        .unwrap();
        std::fs::write(ssh.join("config.d/a.conf"), "Host inc1\nHost box\n").unwrap();
        let mut out = Vec::new();
        read_config(&ssh.join("config"), &dir, &mut out, 0);
        assert_eq!(out, ["box", "gpu", "inc1", "lab"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remote_attachments_go_as_uploads() {
        let mut s = State {
            remote: Some(demo()),
            ..State::default()
        };
        s.attach_pasted_image(b"\x89PNG fake");
        assert!(s.attachments.is_empty(), "attached once it's there");
        let frame = s.outbox.last().expect("sent").clone();
        let msg: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(msg["type"], "upload");
        let req = msg["req"].as_u64().unwrap();
        let name = msg["name"].as_str().unwrap().to_string();
        assert!(name.starts_with("pasted-") && name.ends_with(".png"));
        assert!(!s.uploads.is_empty());
        s.upload_reply(&ServerEvent::Uploaded {
            req: Some(req),
            name,
            path: "/home/u/.local/share/burrow/uploads/X/pasted-1.png".into(),
        });
        assert_eq!(
            s.attachments,
            ["/home/u/.local/share/burrow/uploads/X/pasted-1.png"]
        );
        assert!(s.uploads.is_empty());
        // An upload the connection lost says so.
        s.upload_bytes("notes.txt".into(), b"hi".to_vec());
        s.uploads_lost();
        assert!(s.error.as_deref().unwrap().contains("notes.txt"));
    }

    #[test]
    fn backend_lines_say_what_to_fix() {
        let b = |installed, signed_in, problems: &[&str]| Backend {
            name: "claude".into(),
            bin: "claude".into(),
            installed,
            version: Some("2.1.3".into()),
            signed_in,
            problems: problems.iter().map(|s| s.to_string()).collect(),
        };
        assert!(!backend_line(&b(false, None, &[])).1);
        assert!(
            backend_line(&b(false, None, &[]))
                .0
                .ends_with("not installed")
        );
        assert!(backend_line(&b(true, Some(true), &[])).1);
        assert!(
            backend_line(&b(true, Some(false), &[]))
                .0
                .ends_with("not signed in")
        );
        assert!(!backend_line(&b(true, Some(true), &["too old"])).1);
        assert_eq!(
            version_number("GitHub Copilot CLI 1.0.118."),
            Some("1.0.118")
        );
        assert_eq!(version_number("2.1.331 (Claude Code)"), Some("2.1.331"));
        assert_eq!(version_number("codex-cli 0.172.0"), Some("0.172.0"));
    }
}
