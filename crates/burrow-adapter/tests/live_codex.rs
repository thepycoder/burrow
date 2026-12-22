//! Live test of the Codex adapter against the real `codex` CLI: start
//! (with an approved file change and a command) → read the store → fork at
//! the first turn → edit in place (revert) → bring-back's ephemeral fork →
//! interrupt; and steering a running turn.
//!
//! Skipped unless `BURROW_REAL_CODEX=1`. It uses your own Codex sign-in and
//! ~/.codex, runs about six short turns on `BURROW_CODEX_SMOKE_MODEL`
//! (default `gpt-6-luna`, low effort), and deletes the sessions it made
//! (`thread/delete`). `BURROW_CODEX_BIN` picks the binary.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use burrow_adapter::codex::{CodexAdapter, CodexConfig};
use burrow_adapter::{
    AgentAdapter, AgentEvent, ForkPoint, LiveSession, PermissionAnswer, Prompt, RunOpts,
};
use burrow_protocol::{MessageKind, Role};

/// Collects events until the turn ends, answering permission requests with
/// `allow`.
async fn turn(live: &mut LiveSession, allow: Option<bool>) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    let r = tokio::time::timeout(Duration::from_secs(240), async {
        while let Some(ev) = live.events.recv().await {
            if let (AgentEvent::PermissionRequest { request_id, .. }, Some(a)) = (&ev, allow) {
                let answer = if a {
                    PermissionAnswer::Allow {
                        updated_input: serde_json::Value::Null,
                    }
                } else {
                    PermissionAnswer::Deny {
                        message: "no".into(),
                    }
                };
                live.control.answer_permission(request_id, answer).unwrap();
            }
            let done = matches!(
                ev,
                AgentEvent::TurnComplete { .. } | AgentEvent::Exited { .. }
            );
            out.push(ev);
            if done {
                return;
            }
        }
    })
    .await;
    assert!(r.is_ok(), "turn timed out: {out:#?}");
    out
}

fn reply(events: &[AgentEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn ok(events: &[AgentEvent]) {
    match events.last() {
        Some(AgentEvent::TurnComplete {
            is_error: false, ..
        }) => {}
        other => panic!("turn failed: {other:?}\n{events:#?}"),
    }
}

/// Deletes threads with the app-server's `thread/delete` (`codex delete`
/// fails on a thread that was reverted: it has several rollout files).
async fn delete_threads(bin: &std::path::Path, ids: &[String]) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let Ok(mut child) = tokio::process::Command::new(bin)
        .arg("app-server")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return;
    };
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut msgs = vec![
        serde_json::json!({"id": 0, "method": "initialize", "params": {"clientInfo": {"name": "burrow-test", "title": null, "version": "0"}, "capabilities": null}}),
        serde_json::json!({"method": "initialized"}),
    ];
    // Forks first: a thread can't go while a fork's history refers to it.
    for (i, id) in ids.iter().rev().enumerate() {
        msgs.push(
            serde_json::json!({"id": i + 1, "method": "thread/delete", "params": {"threadId": id}}),
        );
    }
    for m in msgs {
        let _ = stdin.write_all(format!("{m}\n").as_bytes()).await;
    }
    let _ = stdin.flush().await;
    let last = ids.len();
    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        while let Ok(Some(l)) = lines.next_line().await {
            let v: serde_json::Value = serde_json::from_str(&l).unwrap_or_default();
            if v.get("id").and_then(|i| i.as_u64()) == Some(last as u64) {
                return;
            }
        }
    })
    .await;
}

/// The store is written a moment after the events: read until `want`.
async fn read_until(
    adapter: &CodexAdapter,
    sid: &str,
    want: impl Fn(&burrow_adapter::ParsedSession) -> bool,
) -> burrow_adapter::ParsedSession {
    for _ in 0..50 {
        if let Ok(p) = adapter.read_session(sid, None).await
            && want(&p)
        {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    adapter.read_session(sid, None).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn real_codex_start_fork_edit_interrupt() {
    if std::env::var("BURROW_REAL_CODEX").ok().as_deref() != Some("1") {
        eprintln!("skipped: set BURROW_REAL_CODEX=1");
        return;
    }
    let model = std::env::var("BURROW_CODEX_SMOKE_MODEL").unwrap_or_else(|_| "gpt-6-luna".into());
    let adapter = Arc::new(CodexAdapter::new(CodexConfig::default()));
    let st = adapter.check().await;
    assert!(st.is_ok(), "codex check: {st:?}");
    let tmp = tempfile::tempdir().unwrap();
    let made: Arc<Mutex<Vec<String>>> = Arc::default();
    let (adapter2, made2, cwd) = (adapter.clone(), made.clone(), tmp.path().to_path_buf());

    let outcome = tokio::spawn(async move {
        let adapter = adapter2;
        let opts = |mode: &str| RunOpts {
            model: Some(model.clone()),
            effort: Some("low".into()),
            permission_mode: Some(mode.into()),
            ..Default::default()
        };
        let made = |id: &str| made2.lock().unwrap().push(id.to_string());
        // Start in "Ask": the file change asks first.
        let mut live = adapter.start(&cwd, opts("ask")).await.unwrap();
        let sid = live.session_id.clone();
        made(&sid);
        live.control
            .send_user("Create the file note.txt containing the line `burrow-probe-text` (use apply_patch), then run `cat note.txt`, then reply with exactly what it printed and nothing else.")
            .unwrap();
        let evs = turn(&mut live, Some(true)).await;
        ok(&evs);
        assert!(matches!(&evs[0], AgentEvent::SessionIdAssigned { session_id, .. } if *session_id == sid));
        assert!(
            evs.iter().any(|e| matches!(e, AgentEvent::PermissionRequest { tool, .. } if tool == "apply_patch")),
            "{evs:#?}"
        );
        assert!(evs.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, .. } if name == "shell")), "{evs:#?}");
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.txt")).unwrap().trim(),
            "burrow-probe-text"
        );
        assert!(reply(&evs).contains("burrow-probe-text"), "{evs:#?}");
        // The streamed block and its record share `<item id>#0`.
        let (api, index) = evs
            .iter()
            .rev()
            .find_map(|e| match e {
                AgentEvent::TextDelta { api_id, index, .. } => Some((api_id.clone(), *index)),
                _ => None,
            })
            .unwrap();
        let parsed = read_until(&adapter, &sid, |p| p.chain.iter().any(|r| r.uuid == api)).await;
        let msgs = parsed.messages_after(None).unwrap();
        let answer = msgs
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
            .unwrap();
        assert_eq!(answer.api_id.as_deref(), Some(api.as_str()));
        assert_eq!(answer.block_index, Some(index));
        assert!(msgs.iter().any(|m| matches!(&m.kind, MessageKind::ToolUse { name, .. } if name == "apply_patch")));
        let first_prompt = msgs[0].uuid.clone();
        let first_answer = answer.uuid.clone();

        // A second turn, then fork at the end of the first.
        live.control.send_user("Reply with the word second.").unwrap();
        ok(&turn(&mut live, Some(true)).await);
        let parsed = read_until(&adapter, &sid, |p| p.prompt_count() == 2).await;
        assert_eq!(parsed.prompt_count(), 2);
        let at = match parsed.fork_point(&first_prompt, false).unwrap() {
            ForkPoint::At(u) => u,
            other => panic!("{other:?}"),
        };
        assert_eq!(at, first_answer);
        let mut fork = adapter.fork(&cwd, &sid, &at, opts("auto")).await.unwrap();
        let fid = fork.session_id.clone();
        made(&fid);
        assert_ne!(fid, sid);
        fork.control.send_user("Reply with the word branch.").unwrap();
        ok(&turn(&mut fork, Some(true)).await);
        let f = read_until(&adapter, &fid, |p| p.prompt_count() == 2).await;
        // The fork's history is the parent's first turn (same ids), then its own.
        let own = f.messages_after(Some(&at)).unwrap();
        assert_eq!(own[0].role, Role::User, "{own:#?}");
        assert!(own[0].markdown.contains("branch"));
        assert_eq!(f.prompt_count(), 2);
        fork.control.shutdown();

        // Edit the second prompt in place: revert, then send the new text.
        let parsed = adapter.read_session(&sid, None).await.unwrap();
        let second = parsed
            .messages_after(None)
            .unwrap()
            .into_iter()
            .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
            .nth(1)
            .unwrap()
            .uuid;
        let rid = live.control.rewind(&second, Some(&second)).unwrap();
        let r = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(ev) = live.events.recv().await {
                if let AgentEvent::RewindAnswered { request_id, error } = ev
                    && request_id == rid
                {
                    return error;
                }
            }
            Some("no answer".into())
        })
        .await
        .unwrap();
        assert_eq!(r, None);
        live.control.send_user("Reply with the word edited.").unwrap();
        ok(&turn(&mut live, Some(true)).await);
        let parsed = read_until(&adapter, &sid, |p| {
            p.chain.iter().any(|r| r.text.contains("edited"))
        })
        .await;
        let prompts: Vec<String> = parsed
            .messages_after(None)
            .unwrap()
            .into_iter()
            .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
            .map(|m| m.markdown)
            .collect();
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        assert!(prompts[1].contains("edited"), "{prompts:?}");
        assert_eq!(parsed.messages_after(None).unwrap()[0].uuid, first_prompt);

        // Bring-back's throwaway fork writes nothing.
        let before = adapter.scan_sessions().len();
        let last = parsed.last_indexable().unwrap().uuid.clone();
        let mut eph = adapter
            .fork(
                &cwd,
                &sid,
                &last,
                RunOpts {
                    no_persist: true,
                    ..opts("read-only")
                },
            )
            .await
            .unwrap();
        eph.control.send_user("Summarize this conversation in one sentence.").unwrap();
        let evs = turn(&mut eph, Some(false)).await;
        ok(&evs);
        match evs.last() {
            Some(AgentEvent::TurnComplete { result: Some(r), .. }) => assert!(!r.trim().is_empty()),
            other => panic!("no summary: {other:?}"),
        }
        eph.control.shutdown();
        assert_eq!(adapter.scan_sessions().len(), before);

        // Interrupt a long turn, before and after its id is known.
        live.control
            .send_user("Count from 1 to 300, one number per line, nothing else.")
            .unwrap();
        live.control.interrupt().unwrap();
        let evs = turn(&mut live, Some(false)).await;
        match evs.last() {
            Some(AgentEvent::TurnComplete { subtype, is_error: false, .. }) => {
                assert_eq!(subtype, "interrupted")
            }
            other => panic!("not interrupted: {other:?}\n{evs:#?}"),
        }
        live.control.shutdown();
    })
    .await;
    // Clean up whatever was made, pass or fail.
    // A thread still open in an exiting app-server isn't deleted: retry.
    let ids = std::mem::take(&mut *made.lock().unwrap());
    for _ in 0..15 {
        delete_threads(&adapter.cfg.bin, &ids).await;
        adapter.store().scan_sessions();
        if ids.iter().all(|id| adapter.locate(id, None).is_none()) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if let Err(e) = outcome {
        std::panic::resume_unwind(e.into_panic());
    }
}

/// Steering: a message sent into a running turn (`turn/steer`) joins it:
/// one turn, whose reply follows it, and the rollout holds it as a
/// mid-turn prompt.
#[tokio::test(flavor = "multi_thread")]
async fn real_codex_steering() {
    if std::env::var("BURROW_REAL_CODEX").ok().as_deref() != Some("1") {
        eprintln!("skipped: set BURROW_REAL_CODEX=1");
        return;
    }
    let model = std::env::var("BURROW_CODEX_SMOKE_MODEL").unwrap_or_else(|_| "gpt-6-luna".into());
    let adapter = Arc::new(CodexAdapter::new(CodexConfig::default()));
    let tmp = tempfile::tempdir().unwrap();
    let made: Arc<Mutex<Vec<String>>> = Arc::default();
    let (adapter2, made2, cwd) = (adapter.clone(), made.clone(), tmp.path().to_path_buf());
    let outcome = tokio::spawn(async move {
        let adapter = adapter2;
        let opts = RunOpts {
            model: Some(model.clone()),
            effort: Some("low".into()),
            permission_mode: Some("full-access".into()),
            ..Default::default()
        };
        let mut live = adapter.start(&cwd, opts).await.unwrap();
        let sid = live.session_id.clone();
        made2.lock().unwrap().push(sid.clone());
        assert!(live.control.can_steer());
        live.control
            .send_user("Run the shell command `sleep 6` (and nothing else), then reply with one short sentence saying it finished.")
            .unwrap();
        let mut evs = Vec::new();
        let r = tokio::time::timeout(Duration::from_secs(120), async {
            while let Some(ev) = live.events.recv().await {
                let started = matches!(ev, AgentEvent::ToolUse { .. });
                evs.push(ev);
                if started {
                    return;
                }
            }
        })
        .await;
        assert!(r.is_ok(), "no command: {evs:#?}");
        live.control
            .steer(&Prompt::text("Also: end your reply with the word PINEAPPLE."))
            .await
            .unwrap();
        evs.extend(turn(&mut live, Some(true)).await);
        ok(&evs);
        assert!(reply(&evs).contains("PINEAPPLE"), "{evs:#?}");
        let parsed = read_until(&adapter, &sid, |p| p.chain.iter().any(|r| r.text.contains("PINEAPPLE"))).await;
        let msgs = parsed.messages_after(None).unwrap();
        let prompts: Vec<(&str, bool)> = msgs
            .iter()
            .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
            .map(|m| (m.markdown.as_str(), m.unanchorable.is_some()))
            .collect();
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        assert_eq!(prompts[1], ("Also: end your reply with the word PINEAPPLE.", true));
        // The turn is over: nothing to steer.
        assert!(live.control.steer(&Prompt::text("late")).await.is_err());
        live.control.shutdown();
    })
    .await;
    let ids = std::mem::take(&mut *made.lock().unwrap());
    for _ in 0..15 {
        delete_threads(&adapter.cfg.bin, &ids).await;
        adapter.store().scan_sessions();
        if ids.iter().all(|id| adapter.locate(id, None).is_none()) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if let Err(e) = outcome {
        std::panic::resume_unwind(e.into_panic());
    }
}
