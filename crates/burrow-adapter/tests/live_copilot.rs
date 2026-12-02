//! Live test of the Copilot adapter against the real `copilot` CLI:
//! start (with a tool call) → read the store → fork → resume → permission.
//!
//! Skipped unless `BURROW_REAL_COPILOT=1`. It uses your own Copilot sign-in
//! and ~/.copilot, spends about four premium requests on
//! `BURROW_COPILOT_SMOKE_MODEL` (default `claude-haiku-5.5`), and deletes the
//! sessions it made. `BURROW_COPILOT_BIN` picks the binary.

use std::time::Duration;

use burrow_adapter::copilot::{CopilotAdapter, CopilotConfig};
use burrow_adapter::{AgentAdapter, AgentEvent, ForkPoint, LiveSession, PermissionAnswer, RunOpts};
use burrow_protocol::{MessageKind, Role};

/// Collects events until the turn ends, answering permission requests with
/// `allow`.
async fn turn(live: &mut LiveSession, allow: Option<bool>) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    let r = tokio::time::timeout(Duration::from_secs(180), async {
        while let Some(ev) = live.events.recv().await {
            if let (
                AgentEvent::PermissionRequest {
                    request_id, input, ..
                },
                Some(a),
            ) = (&ev, allow)
            {
                let answer = if a {
                    PermissionAnswer::Allow {
                        updated_input: input.clone(),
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

#[tokio::test]
async fn real_copilot_start_fork_resume_permission() {
    if std::env::var("BURROW_REAL_COPILOT").ok().as_deref() != Some("1") {
        eprintln!("skipped: set BURROW_REAL_COPILOT=1");
        return;
    }
    let model =
        std::env::var("BURROW_COPILOT_SMOKE_MODEL").unwrap_or_else(|_| "claude-haiku-5.5".into());
    let adapter = CopilotAdapter::new(CopilotConfig::default());
    let st = adapter.check().await;
    assert!(st.is_ok(), "copilot check: {st:?}");
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    std::fs::write(cwd.join("note.txt"), "burrow-probe-text\n").unwrap();
    let opts = || RunOpts {
        model: Some(model.clone()),
        ..Default::default()
    };
    let mut made: Vec<String> = Vec::new();

    let result = async {
        // Start, with a read-only tool call (no permission needed).
        let mut live = adapter.start(&cwd, opts()).await.unwrap();
        let sid = live.session_id.clone();
        made.push(sid.clone());
        live.control
            .send_user("Run the shell command `cat note.txt` (one tool call), then reply with exactly what it printed and nothing else.")
            .unwrap();
        let evs = turn(&mut live, Some(true)).await;
        ok(&evs);
        assert!(matches!(&evs[0], AgentEvent::SessionIdAssigned { session_id, .. } if *session_id == sid));
        assert!(evs.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, .. } if name == "bash")), "{evs:#?}");
        assert!(reply(&evs).contains("burrow-probe-text"), "{evs:#?}");
        // The streamed block and its record share messageId#block.
        let (api, index) = evs
            .iter()
            .rev()
            .find_map(|e| match e {
                AgentEvent::TextDelta { api_id, index, .. } => Some((api_id.clone(), *index)),
                _ => None,
            })
            .unwrap();
        let parsed = adapter.read_session(&sid, Some(&cwd)).await.unwrap();
        let msgs = parsed.messages_after(None).unwrap();
        let answer = msgs
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
            .unwrap();
        assert!(answer.markdown.contains("burrow-probe-text"));
        assert_eq!(answer.api_id.as_deref(), Some(api.as_str()));
        assert_eq!(answer.block_index, Some(index));
        assert!(msgs.iter().any(|m| matches!(m.kind, MessageKind::ToolUse { .. })));
        assert!(msgs.iter().any(|m| matches!(m.kind, MessageKind::ToolResult { .. })));
        live.control.shutdown();

        // Fork at the end of that turn: the branch knows the history.
        let at = match parsed.fork_point(&answer.uuid, false).unwrap() {
            ForkPoint::At(u) => u,
            other => panic!("{other:?}"),
        };
        let child_id = uuid::Uuid::new_v4().to_string();
        made.push(child_id.clone());
        let mut child = adapter
            .fork(
                &cwd,
                &sid,
                &at,
                RunOpts {
                    session_id: Some(child_id.clone()),
                    ..opts()
                },
            )
            .await
            .unwrap();
        assert_eq!(child.session_id, child_id);
        child
            .control
            .send_user("Without using any tools: what text did the file contain? Reply with just that text.")
            .unwrap();
        let evs = turn(&mut child, Some(false)).await;
        ok(&evs);
        assert!(reply(&evs).contains("burrow-probe-text"), "{evs:#?}");
        let cp = adapter.read_session(&child_id, Some(&cwd)).await.unwrap();
        let own = cp.messages_after(Some(&at)).unwrap();
        assert_eq!(own.first().map(|m| m.role), Some(Role::User), "{own:#?}");
        assert!(own.iter().any(|m| m.role == Role::Assistant && m.markdown.contains("burrow-probe-text")));
        child.control.shutdown();
        // The parent is unchanged by the fork.
        let again = adapter.read_session(&sid, Some(&cwd)).await.unwrap();
        assert_eq!(again.chain.len(), parsed.chain.len());

        // Resume the parent, and a command that needs permission.
        let mut live = adapter.resume(&cwd, &sid, opts()).await.unwrap();
        live.control
            .send_user("Create an empty file named made.txt by running the shell command `touch made.txt`. Then reply with one word: done.")
            .unwrap();
        let evs = turn(&mut live, Some(true)).await;
        ok(&evs);
        assert!(
            evs.iter().any(|e| matches!(e, AgentEvent::PermissionRequest { .. })),
            "expected a permission request: {evs:#?}"
        );
        assert!(cwd.join("made.txt").exists(), "{evs:#?}");
        live.control.shutdown();
        let list = adapter.scan_sessions();
        assert!(list.iter().any(|s| s.session_id == sid && s.message_count == 2));
    }
    .await;
    for id in made {
        let _ = std::fs::remove_dir_all(adapter.sessions_dir().join(id));
    }
    result
}
