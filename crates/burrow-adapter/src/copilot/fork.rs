//! Forking a Copilot session at a chosen event, the way Copilot's own
//! `/fork` does it: a new session folder whose `events.jsonl` is the
//! parent's up to that event (same event ids), with the new id in
//! `session.start` and a `session.info` fork note at the end. The CLI then
//! loads it like any saved session (`session/load` over ACP), so the fork
//! starts with the parent's history and nothing of the parent changes.
//!
//! ACP has no fork call; this was verified against Copilot CLI 1.0.109: a
//! loaded fork answers from the copied history.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use super::events::{event_id, parse_workspace, yaml_value};

/// Bookkeeping that closes the turn a fork is cut in; kept when it
/// directly follows the cut event.
const TRAILING: &[&str] = &[
    "assistant.turn_end",
    "session.usage_record",
    "session.usage_checkpoint",
    "hook.start",
    "hook.end",
];

/// `client_name` of a fork that is deleted when its process exits (Burrow's
/// bring-back summary): session lists skip it.
pub const THROWAWAY_CLIENT: &str = "burrow-throwaway";
/// `client_name` of the forks Burrow keeps.
pub const CLIENT: &str = "burrow";

/// Files of a session folder that belong to that session alone.
const NOT_COPIED: &[&str] = &["events.jsonl", "workspace.yaml", ".workspace-fork.lock"];

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Writes session `new_id` under `state_dir` (`<COPILOT_HOME>/session-state`)
/// as a fork of `parent_id` that ends with the event of record
/// `cut_record` (an event id, or a record uuid derived from one), naming
/// `client` as the client that made it (see [`THROWAWAY_CLIENT`]). Returns
/// the new session's folder.
pub fn write_fork(
    state_dir: &Path,
    parent_id: &str,
    cut_record: &str,
    new_id: &str,
    client: &str,
) -> anyhow::Result<PathBuf> {
    let src = state_dir.join(parent_id);
    let dst = state_dir.join(new_id);
    if dst.exists() {
        bail!("session {new_id} already exists");
    }
    let cut = event_id(cut_record);
    let events = fs::File::open(src.join("events.jsonl"))
        .with_context(|| format!("open the events of session {parent_id}"))?;
    let mut kept: Vec<String> = Vec::new();
    let mut found = false;
    let mut last_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    for line in BufReader::new(events).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(mut v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let ty = v
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if found && !TRAILING.contains(&ty.as_str()) {
            break;
        }
        let id = v.get("id").and_then(Value::as_str).map(str::to_string);
        let line = if ty == "session.start" {
            if cwd.is_none() {
                cwd = v
                    .pointer("/data/context/cwd")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if let Some(d) = v.get_mut("data").and_then(Value::as_object_mut) {
                d.insert("sessionId".into(), json!(new_id));
                d.insert("startTime".into(), json!(now_rfc3339()));
            }
            v.to_string()
        } else {
            line
        };
        kept.push(line);
        if id.is_some() {
            last_id = id.clone();
        }
        if id.as_deref() == Some(cut) {
            found = true;
        }
    }
    if !found {
        bail!("event {cut} is not in session {parent_id}");
    }
    let ws = fs::read_to_string(src.join("workspace.yaml"))
        .map(|raw| parse_workspace(&raw))
        .unwrap_or_default();
    let title = ws.name.clone().unwrap_or_else(|| "Copilot session".into());
    let now = now_rfc3339();
    kept.push(
        json!({
            "type": "session.info",
            "data": {
                "infoType": "fork",
                "message": format!("Forked from \"{title}\" ({parent_id}) by Burrow."),
            },
            "id": uuid::Uuid::new_v4().to_string(),
            "timestamp": now,
            "parentId": last_id,
        })
        .to_string(),
    );

    // Write into a temporary folder and rename it into place, so the CLI
    // (or Burrow's own watcher) never sees half a session.
    let tmp = state_dir.join(format!(".{new_id}.burrow-tmp"));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let result = (|| -> anyhow::Result<()> {
        copy_extras(&src, &tmp);
        let mut f = fs::File::create(tmp.join("events.jsonl"))?;
        for l in &kept {
            f.write_all(l.as_bytes())?;
            f.write_all(b"\n")?;
        }
        f.sync_all()?;
        let cwd = ws.cwd.clone().or(cwd).unwrap_or_default();
        let yaml = format!(
            "id: {new_id}\ncwd: {}\nclient_name: {client}\nlast_client_name: {client}\nname: {}\nuser_named: false\nsummary_count: 0\nfork_count: 0\ncreated_at: {now}\nupdated_at: {now}\n",
            yaml_value(&cwd),
            yaml_value(&format!("{title} (branch)")),
        );
        fs::write(tmp.join("workspace.yaml"), yaml)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in ["events.jsonl", "workspace.yaml"] {
                let _ = fs::set_permissions(tmp.join(f), fs::Permissions::from_mode(0o600));
            }
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700));
        }
        fs::rename(&tmp, &dst)?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    Ok(dst)
}

/// Copies the session's other files (its scratch `files/`, plan, to-do
/// database, checkpoints), best effort: the history is what matters.
fn copy_extras(src: &Path, dst: &Path) {
    let Ok(rd) = fs::read_dir(src) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let n = name.to_string_lossy();
        if NOT_COPIED.contains(&n.as_ref()) || n.ends_with(".lock") {
            continue;
        }
        if let Err(err) = copy_tree(&e.path(), &dst.join(&name)) {
            tracing::debug!("fork: not copying {}: {err}", e.path().display());
        }
    }
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.is_dir() {
        fs::create_dir_all(to)?;
        for e in fs::read_dir(from)?.flatten() {
            copy_tree(&e.path(), &to.join(e.file_name()))?;
        }
        Ok(())
    } else if meta.is_file() {
        fs::copy(from, to).map(|_| ())
    } else {
        Ok(()) // symlinks and the like stay behind
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copilot::events::{parse_str, tests::sample};

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("session-state");
        let parent = state.join("S");
        fs::create_dir_all(parent.join("files")).unwrap();
        fs::write(parent.join("events.jsonl"), sample()).unwrap();
        fs::write(
            parent.join("workspace.yaml"),
            "id: S\ncwd: /w/p/\nname: Run cat\nuser_named: false\n",
        )
        .unwrap();
        fs::write(parent.join("files/notes.md"), "scratch").unwrap();
        fs::write(parent.join(".workspace-fork.lock"), "").unwrap();
        (tmp, state)
    }

    #[test]
    fn fork_keeps_history_up_to_the_cut() {
        let (_tmp, state) = setup();
        let dir = write_fork(&state, "S", "a2", "NEW", CLIENT).unwrap();
        let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let p = parse_str(&raw);
        assert_eq!(p.session_id.as_deref(), Some("NEW"));
        // Up to the end of turn 0 (with its turn_end), not the second prompt.
        let uuids: Vec<_> = p.chain.iter().map(|r| r.uuid.as_str()).collect();
        assert_eq!(uuids, ["u1", "a1:think", "a1:tool0", "r1", "a2"]);
        assert!(raw.contains("\"id\":\"te2\""));
        assert!(!raw.contains("\"id\":\"sd\""));
        let last: Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
        assert_eq!(last["type"], "session.info");
        assert_eq!(last["parentId"], "te2");
        // The parent is untouched; other files are copied, locks aren't.
        assert_eq!(
            fs::read_to_string(state.join("S/events.jsonl")).unwrap(),
            sample()
        );
        assert_eq!(
            fs::read_to_string(dir.join("files/notes.md")).unwrap(),
            "scratch"
        );
        assert!(!dir.join(".workspace-fork.lock").exists());
        let ws = parse_workspace(&fs::read_to_string(dir.join("workspace.yaml")).unwrap());
        assert_eq!(ws.id.as_deref(), Some("NEW"));
        assert_eq!(ws.cwd.as_deref(), Some("/w/p"));
        assert_eq!(ws.name.as_deref(), Some("Run cat (branch)"));
        assert_eq!(ws.client_name.as_deref(), Some(CLIENT));
        // Messages after the fork point: none yet.
        assert!(p.messages_after(Some("a2")).unwrap().is_empty());
    }

    #[test]
    fn fork_at_a_part_record_and_errors() {
        let (_tmp, state) = setup();
        let dir = write_fork(&state, "S", "a1:tool0", "N2", CLIENT).unwrap();
        let p = parse_str(&fs::read_to_string(dir.join("events.jsonl")).unwrap());
        assert_eq!(p.chain.last().unwrap().uuid, "a1:tool0");
        assert!(write_fork(&state, "S", "nope", "N3", CLIENT).is_err());
        assert!(!state.join("N3").exists());
        assert!(
            write_fork(&state, "S", "a2", "N2", CLIENT).is_err(),
            "exists"
        );
    }
}
