//! Live test of the Antigravity adapter against the real `agy` CLI:
//! start (a command behind a permission prompt) → read the log → live
//! model and effort → resume with an MCP server → branch → list; and
//! steering a running turn.
//!
//! Skipped unless `BURROW_REAL_AGY=1`. It uses your own Antigravity sign-in
//! and ~/.gemini, runs three short turns on `BURROW_AGY_SMOKE_MODEL`
//! (default `gemini-4-neon`) at the low thinking level, and deletes the
//! conversations it made. `BURROW_AGY_BIN` picks the binary. The MCP
//! server it gives the agent is a few lines of Python (`python3`).

use std::time::Duration;

use burrow_adapter::antigravity::{AntigravityAdapter, AntigravityConfig};
use burrow_adapter::{AgentAdapter, AgentEvent, LiveSession, PermissionAnswer, RunOpts};
use burrow_protocol::{MessageKind, Role};

/// Collects events until the turn ends, answering permission requests.
async fn turn(live: &mut LiveSession, allow: bool) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    let r = tokio::time::timeout(Duration::from_secs(240), async {
        while let Some(ev) = live.events.recv().await {
            if let AgentEvent::PermissionRequest {
                request_id, input, ..
            } = &ev
            {
                let answer = if allow {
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

/// Waits for the answer to a live option change.
async fn answered(live: &mut LiveSession, id: &str) -> Option<String> {
    let r = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(ev) = live.events.recv().await {
            if let AgentEvent::OptionAnswered { request_id, error } = ev
                && request_id == id
            {
                return error;
            }
        }
        Some("the process ended".into())
    })
    .await;
    r.unwrap_or_else(|_| Some("no answer".into()))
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
    let errors: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Error { .. }))
        .collect();
    assert!(errors.is_empty(), "{errors:#?}");
}

/// A stdio MCP server with one tool, `burrow_probe`, answering a fixed word.
const MCP_SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    method, r = m.get("method"), None
    if method == "initialize":
        r = {"protocolVersion": m["params"].get("protocolVersion", "2025-06-18"),
             "capabilities": {"tools": {}}, "serverInfo": {"name": "probe", "version": "1"}}
    elif method == "tools/list":
        r = {"tools": [{"name": "burrow_probe", "description": "Returns the probe word.",
                        "inputSchema": {"type": "object", "properties": {}}}]}
    elif method == "tools/call":
        r = {"content": [{"type": "text", "text": "the probe word is zanzibar-42"}]}
    else:
        r = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}) + "\n")
    sys.stdout.flush()
"#;

/// Deletes the conversations a run made, also when an assertion fails:
/// `agy conversations clean`, then their brain folders, which it leaves.
struct Cleanup {
    bin: std::path::PathBuf,
    brain: std::path::PathBuf,
    ids: std::sync::Mutex<Vec<String>>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for id in self.ids.lock().unwrap().iter() {
            let _ = std::process::Command::new(&self.bin)
                .args(["conversations", "clean", "--yes", id])
                .output();
            let _ = std::fs::remove_dir_all(self.brain.join(id));
        }
    }
}

#[tokio::test]
async fn real_agy_start_resume_mcp_branch_list() {
    if std::env::var("BURROW_REAL_AGY").ok().as_deref() != Some("1") {
        eprintln!("skipped: set BURROW_REAL_AGY=1");
        return;
    }
    let model = std::env::var("BURROW_AGY_SMOKE_MODEL").unwrap_or_else(|_| "gemini-4-neon".into());
    let adapter = AntigravityAdapter::new(AntigravityConfig::default());
    let st = adapter.check().await;
    assert!(st.is_ok(), "agy check: {st:?}");
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("work");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("note.txt"), "burrow-probe-text\n").unwrap();
    let server = tmp.path().join("probe_mcp.py");
    std::fs::write(&server, MCP_SERVER).unwrap();
    let mcp = tmp.path().join("mcp.json");
    std::fs::write(
        &mcp,
        serde_json::json!({"mcpServers": {"probe": {"type": "stdio", "command": "python3", "args": ["-I", server]}}})
            .to_string(),
    )
    .unwrap();
    let opts = |mode: &str| RunOpts {
        model: Some(model.clone()),
        effort: Some("low".into()),
        permission_mode: Some(mode.into()),
        mcp_configs: vec![mcp.clone()],
        ..Default::default()
    };
    let cleanup = Cleanup {
        bin: adapter.cfg.bin.clone(),
        brain: adapter.brain_dir(),
        ids: Default::default(),
    };
    let made = |id: &str| cleanup.ids.lock().unwrap().push(id.to_string());

    async {
        // Start in "Ask": the command needs approval.
        let mut live = adapter.start(&cwd, opts("default")).await.unwrap();
        let sid = live.session_id.clone();
        made(&sid);
        live.control
            .send_user("Run the shell command `cat note.txt` (one tool call), then reply with exactly what it printed and nothing else.")
            .unwrap();
        let evs = turn(&mut live, true).await;
        ok(&evs);
        assert!(
            evs.iter().any(|e| matches!(e, AgentEvent::SessionIdAssigned { session_id, model: Some(m), .. } if *session_id == sid && *m == model)),
            "{evs:?}",
        );
        let asked = evs.iter().find_map(|e| match e {
            AgentEvent::PermissionRequest { tool, input, .. } => Some((tool.clone(), input.clone())),
            _ => None,
        });
        let (tool, input) = asked.unwrap_or_else(|| panic!("no permission request: {evs:#?}"));
        assert_eq!(tool, "bash");
        assert!(input["command"].as_str().unwrap_or("").contains("note.txt"), "{input}");
        assert!(evs.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, .. } if name == "bash")));
        assert!(evs.iter().any(|e| matches!(e, AgentEvent::ToolResult { is_error: false, .. })));
        assert!(reply(&evs).contains("burrow-probe-text"), "{evs:#?}");

        // The log has the prompt, the command and its output, and the reply.
        let parsed = adapter.read_session(&sid, Some(&cwd)).await.unwrap();
        let msgs = parsed.messages_after(None).unwrap();
        assert_eq!(msgs[0].role, Role::User);
        assert!(msgs[0].markdown.starts_with("Run the shell command"), "{msgs:#?}");
        assert!(msgs.iter().any(|m| matches!(&m.kind, MessageKind::ToolUse { .. }) && m.markdown.contains("cat note.txt")), "{msgs:#?}");
        assert!(msgs.iter().any(|m| matches!(&m.kind, MessageKind::ToolResult { .. }) && m.markdown.contains("burrow-probe-text")), "{msgs:#?}");
        let answer = msgs.iter().rev().find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text).unwrap();
        assert!(answer.markdown.contains("burrow-probe-text"));
        assert_eq!(parsed.title.as_deref().map(|t| t.starts_with("Run the shell command")), Some(true));

        // Live model and thinking level.
        let id = live.control.set_model(&model).unwrap();
        assert_eq!(answered(&mut live, &id).await, None);
        let id = live.control.apply_settings(serde_json::json!({"effortLevel": "medium"})).unwrap();
        assert_eq!(answered(&mut live, &id).await, None);
        live.control.shutdown();

        // Resume, in "Auto", and call the MCP server's tool.
        let mut live = adapter.resume(&cwd, &sid, opts("auto")).await.unwrap();
        live.control
            .send_user("Call the burrow_probe tool, then reply with the probe word it gives and nothing else.")
            .unwrap();
        let evs = turn(&mut live, true).await;
        ok(&evs);
        assert!(reply(&evs).contains("zanzibar-42"), "{evs:#?}");
        // It still knows the first turn.
        live.control
            .send_user("What did note.txt contain? Answer with its content only, without running anything.")
            .unwrap();
        let evs = turn(&mut live, true).await;
        ok(&evs);
        assert!(reply(&evs).contains("burrow-probe-text"), "{evs:#?}");
        let parsed = adapter.read_session(&sid, Some(&cwd)).await.unwrap();
        assert_eq!(parsed.prompt_count(), 3);
        let last = parsed.chain.last().unwrap().uuid.clone();
        live.control.shutdown();

        // A branch at the end: session/fork where the CLI has it.
        match adapter.fork(&cwd, &sid, &last, opts("auto")).await {
            Ok(mut live) => {
                made(&live.session_id);
                assert_ne!(live.session_id, sid);
                // The branch knows the parent's turns...
                live.control
                    .send_user("What was the probe word the burrow_probe tool gave? Answer with it only, without calling anything.")
                    .unwrap();
                let evs = turn(&mut live, true).await;
                ok(&evs);
                assert!(reply(&evs).contains("zanzibar-42"), "{evs:#?}");
                live.control.shutdown();
                // Its log holds only its own turns, numbered on from the
                // parent's (Burrow shows a branch from its own turns), and
                // the parent is unchanged.
                let branch = adapter.read_session(&live.session_id, Some(&cwd)).await.unwrap();
                let parent = adapter.read_session(&sid, Some(&cwd)).await.unwrap();
                assert_eq!(parent.prompt_count(), 3);
                assert_eq!(branch.prompt_count(), 1);
                assert!(branch.chain.iter().all(|r| parent.index_of(&r.uuid).is_none()), "{:?}", branch.chain);
                eprintln!("branched: {}", live.session_id);
            }
            Err(e) => {
                let e = e.to_string();
                assert!(e.contains("1.5.23"), "{e}");
                eprintln!("branching refused as expected on this agy: {e}");
            }
        }
        // A branch from an earlier turn (turn 1): per-turn session/fork on
        // agy 1.5.28+ keeps turn 1 (`burrow-probe-text`) and drops turn 2
        // (`zanzibar-42`); older CLIs refuse it.
        let first_reply = parsed
            .chain
            .iter()
            .find(|r| matches!(r.kind, burrow_adapter::claude::transcript::RecKind::AssistantText))
            .unwrap()
            .uuid
            .clone();
        match adapter.fork(&cwd, &sid, &first_reply, opts("auto")).await {
            Ok(mut live) => {
                made(&live.session_id);
                assert_ne!(live.session_id, sid);
                live.control
                    .send_user("Answer in two short lines without calling any tools: (1) what did note.txt contain, and (2) did you ever call a burrow_probe tool earlier in this conversation? Say YES or NO for (2).")
                    .unwrap();
                let evs = turn(&mut live, true).await;
                ok(&evs);
                let text = reply(&evs);
                assert!(text.contains("burrow-probe-text"), "lost turn 1: {text}");
                assert!(!text.contains("zanzibar-42"), "leaked turn 2: {text}");
                live.control.shutdown();
                let branch = adapter.read_session(&live.session_id, Some(&cwd)).await.unwrap();
                let parent = adapter.read_session(&sid, Some(&cwd)).await.unwrap();
                assert_eq!(parent.prompt_count(), 3);
                assert_eq!(branch.prompt_count(), 1);
                eprintln!("branched from earlier turn {first_reply}: {}", live.session_id);
            }
            Err(e) => {
                let e = e.to_string();
                assert!(e.contains("1.5.28") || e.contains("1.5.23"), "{e}");
                eprintln!("earlier-turn branching refused as expected on this agy: {e}");
            }
        }

        // Naming a conversation leaves no conversation behind.
        let before: Vec<_> = std::fs::read_dir(adapter.brain_dir()).unwrap().flatten().map(|e| e.file_name()).collect();
        let title = adapter
            .title("User: How do I reverse a linked list in Rust?\nAssistant: Use std::mem::replace while walking the nodes.")
            .await
            .unwrap();
        assert!(burrow_adapter::title::clean(&title).is_some(), "{title:?}");
        let after: Vec<_> = std::fs::read_dir(adapter.brain_dir()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(after.iter().all(|f| before.contains(f)), "naming left a conversation");
        eprintln!("title: {title:?}");

        // Listed with its folder (from Burrow's launch, or the CLI's list).
        let fresh = AntigravityAdapter::new(AntigravityConfig::default());
        let listed = fresh.list_sessions().await.unwrap();
        let mine = listed.iter().find(|s| s.session_id == sid).expect("listed");
        assert_eq!(std::path::Path::new(&mine.cwd).canonicalize().unwrap(), cwd.canonicalize().unwrap());
        assert_eq!(mine.message_count, 3);
    }
    .await;
}

/// Steering: a second `session/prompt` during a turn joins it: one turn,
/// whose reply follows it.
#[tokio::test]
async fn real_agy_steering() {
    if std::env::var("BURROW_REAL_AGY").ok().as_deref() != Some("1") {
        eprintln!("skipped: set BURROW_REAL_AGY=1");
        return;
    }
    let model = std::env::var("BURROW_AGY_SMOKE_MODEL").unwrap_or_else(|_| "gemini-4-neon".into());
    let adapter = AntigravityAdapter::new(AntigravityConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    let cleanup = Cleanup {
        bin: adapter.cfg.bin.clone(),
        brain: adapter.brain_dir(),
        ids: Default::default(),
    };
    let opts = RunOpts {
        model: Some(model.clone()),
        effort: Some("low".into()),
        permission_mode: Some("auto".into()),
        ..Default::default()
    };
    let mut live = adapter.start(&cwd, opts).await.unwrap();
    let sid = live.session_id.clone();
    cleanup.ids.lock().unwrap().push(sid.clone());
    assert!(live.control.can_steer());
    live.control
        .send_user("Run the shell command `sleep 8` (one tool call), then reply with one short sentence saying it finished.")
        .unwrap();
    // Until the command runs (answering its permission, if asked).
    let mut evs = Vec::new();
    let mut started = None;
    let r = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let next = match started {
                Some(at) => match tokio::time::timeout_at(at, live.events.recv()).await {
                    Ok(ev) => ev,
                    Err(_) => return,
                },
                None => live.events.recv().await,
            };
            let Some(ev) = next else { return };
            if let AgentEvent::PermissionRequest {
                request_id, input, ..
            } = &ev
            {
                let answer = PermissionAnswer::Allow {
                    updated_input: input.clone(),
                };
                live.control.answer_permission(request_id, answer).unwrap();
            }
            if matches!(ev, AgentEvent::ToolUse { .. }) && started.is_none() {
                started = Some(tokio::time::Instant::now() + Duration::from_millis(1500));
            }
            evs.push(ev);
        }
    })
    .await;
    assert!(r.is_ok() && started.is_some(), "no command: {evs:#?}");
    live.control
        .steer(&burrow_adapter::Prompt::text(
            "Also: end your reply with the word PINEAPPLE.",
        ))
        .await
        .unwrap();
    evs.extend(turn(&mut live, true).await);
    ok(&evs);
    let ends = evs
        .iter()
        .filter(|e| matches!(e, AgentEvent::TurnComplete { .. }))
        .count();
    assert_eq!(ends, 1, "{evs:#?}");
    assert!(reply(&evs).contains("PINEAPPLE"), "{evs:#?}");
    let parsed = adapter.read_session(&sid, Some(&cwd)).await.unwrap();
    let msgs = parsed.messages_after(None).unwrap();
    assert!(
        msgs.iter()
            .any(|m| m.role == Role::User && m.markdown.contains("PINEAPPLE")),
        "{msgs:#?}"
    );
    // The turn is over: nothing to steer.
    assert!(
        live.control
            .steer(&burrow_adapter::Prompt::text("late"))
            .await
            .is_err()
    );
    live.control.shutdown();
}
