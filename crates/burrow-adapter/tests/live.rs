//! Live adapter tests: start → resume → fork → permissions → interrupt.
//!
//! * Always run against `fake-claude`.
//! * `BURROW_REAL_CLAUDE=mock` also runs them against the real `claude` binary
//!   talking to `tools/mock-anthropic/server.mjs` (needs `node`; no login, no
//!   network; the child gets an empty environment).
//! * `BURROW_REAL_CLAUDE=login` runs start/resume/fork against the real API
//!   with your own login (costs a few cents; uses `BURROW_SMOKE_MODEL`,
//!   default `haiku`). Run only on a machine with a logged-in `claude`.
//!   `real_claude_steering` (login only) steers two turns, and deletes the
//!   session it made.

use std::path::{Path, PathBuf};
use std::time::Duration;

use burrow_adapter::claude::{ClaudeAdapter, ClaudeConfig};
use burrow_adapter::{AgentAdapter, AgentEvent, ForkPoint, LiveSession, PermissionAnswer, RunOpts};
use burrow_protocol::MessageKind;

struct Rig {
    adapter: ClaudeAdapter,
    cwd: PathBuf,
    /// Prompt that makes the model call Bash with a command needing permission.
    tool_prompt: Option<String>,
    /// Prompt that streams long enough to interrupt.
    slow_prompt: Option<String>,
    /// Can we assert on the reply text ("I see N user texts")?
    echo_replies: bool,
    model: Option<String>,
    _tmp: tempfile::TempDir,
    _mock: Option<std::process::Child>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(m) = &mut self._mock {
            let _ = m.kill();
        }
    }
}

fn fake_rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let adapter = ClaudeAdapter::new(ClaudeConfig {
        bin: burrow_adapter::testing::fake_claude_bin(),
        config_dir: Some(tmp.path().join("claude")),
        entrypoint: None,
        extra_env: vec![("FAKE_CLAUDE_DELAY_MS".into(), "1".into())],
        env_clear: false,
    });
    Rig {
        adapter,
        cwd,
        tool_prompt: Some("please [[tool:touch made.txt]]".into()),
        slow_prompt: Some("go [[slow]]".into()),
        echo_replies: true,
        model: None,
        _tmp: tmp,
        _mock: None,
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn real_rig() -> Option<Rig> {
    let mode = std::env::var("BURROW_REAL_CLAUDE").ok()?;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let bin = std::env::var_os("BURROW_CLAUDE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| "claude".into());
    match mode.as_str() {
        "mock" => {
            let port = free_port();
            let server =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-anthropic/server.mjs");
            let mock = std::process::Command::new("node")
                .arg(server)
                .arg(port.to_string())
                .spawn()
                .unwrap();
            std::thread::sleep(Duration::from_millis(700));
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let adapter = ClaudeAdapter::new(ClaudeConfig {
                bin,
                config_dir: Some(home.join(".claude")),
                entrypoint: None,
                extra_env: vec![
                    ("HOME".into(), home.display().to_string()),
                    (
                        "ANTHROPIC_BASE_URL".into(),
                        format!("http://127.0.0.1:{port}"),
                    ),
                    ("ANTHROPIC_API_KEY".into(), "sk-ant-dummy".into()),
                    (
                        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
                        "1".into(),
                    ),
                    ("DISABLE_TELEMETRY".into(), "1".into()),
                    ("DISABLE_AUTOUPDATER".into(), "1".into()),
                ],
                env_clear: true,
            });
            Some(Rig {
                adapter,
                cwd,
                tool_prompt: Some("please run TOOL:touch made.txt".into()),
                slow_prompt: Some("go SLOW".into()),
                echo_replies: true,
                model: None,
                _tmp: tmp,
                _mock: Some(mock),
            })
        }
        "login" => {
            let adapter = ClaudeAdapter::new(ClaudeConfig {
                bin,
                ..ClaudeConfig::default()
            });
            Some(Rig {
                adapter,
                cwd,
                tool_prompt: None,
                slow_prompt: None,
                echo_replies: false,
                model: Some(std::env::var("BURROW_SMOKE_MODEL").unwrap_or_else(|_| "haiku".into())),
                _tmp: tmp,
                _mock: None,
            })
        }
        other => panic!("BURROW_REAL_CLAUDE must be `mock` or `login`, got {other:?}"),
    }
}

struct Turn {
    text: String,
    deltas: String,
    is_error: bool,
    session_id: Option<String>,
    permission_requests: Vec<(String, String)>,
}

async fn run_turn(live: &mut LiveSession, prompt: &str, on_perm: Option<PermissionAnswer>) -> Turn {
    live.control.send_user(prompt).unwrap();
    let mut t = Turn {
        text: String::new(),
        deltas: String::new(),
        is_error: false,
        session_id: None,
        permission_requests: vec![],
    };
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(120), live.events.recv())
            .await
            .expect("turn timed out")
            .expect("event stream ended");
        match ev {
            AgentEvent::SessionIdAssigned { session_id, .. } => t.session_id = Some(session_id),
            AgentEvent::TextDelta { text, .. } => t.deltas.push_str(&text),
            AgentEvent::PermissionRequest {
                request_id, tool, ..
            } => {
                t.permission_requests.push((request_id.clone(), tool));
                let ans = on_perm.clone().expect("unexpected permission request");
                live.control.answer_permission(&request_id, ans).unwrap();
            }
            AgentEvent::TurnComplete {
                is_error, result, ..
            } => {
                t.is_error = is_error;
                t.text = result.unwrap_or_default();
                return t;
            }
            AgentEvent::Exited { code, stderr_tail } => {
                panic!("exited early ({code:?}): {stderr_tail}")
            }
            _ => {}
        }
    }
}

fn opts(r: &Rig, mode: &str, session_id: Option<String>) -> RunOpts {
    RunOpts {
        model: r.model.clone(),
        permission_mode: Some(mode.into()),
        session_id,
        ..Default::default()
    }
}

async fn scenario(r: Rig) {
    let a = &r.adapter;
    let st = a.check().await;
    assert!(st.version_ok, "{st:?}");
    assert!(st.missing_flags.is_empty(), "{st:?}");

    // 1. New root session with a pre-assigned id.
    let root_id = uuid::Uuid::new_v4().to_string();
    let mut live = a
        .start(&r.cwd, opts(&r, "auto", Some(root_id.clone())))
        .await
        .unwrap();
    let t1 = run_turn(&mut live, "first question", None).await;
    assert!(!t1.is_error, "{}", t1.text);
    assert_eq!(t1.session_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(
        t1.deltas.trim(),
        t1.text.trim(),
        "deltas should add up to the reply"
    );
    if r.echo_replies {
        assert!(
            t1.text.contains("I see 1 user texts: [first question]"),
            "{}",
            t1.text
        );
    }
    live.control.shutdown();

    // The transcript is readable and the reply is anchorable.
    let parsed = a.read_session(&root_id, Some(&r.cwd)).await.unwrap();
    let msgs = parsed.messages_after(None).unwrap();
    let reply = msgs
        .iter()
        .find(|m| m.kind == MessageKind::Text && m.role == burrow_protocol::Role::Assistant)
        .unwrap();
    assert!(reply.is_anchorable());
    let fork_at = match parsed.fork_point(&reply.uuid, false).unwrap() {
        ForkPoint::At(u) => u,
        other => panic!("{other:?}"),
    };

    // 2. Resume with a second turn (fresh process).
    let mut live = a
        .resume(&r.cwd, &root_id, opts(&r, "auto", None))
        .await
        .unwrap();
    let t2 = run_turn(&mut live, "second question", None).await;
    if r.echo_replies {
        assert!(
            t2.text
                .contains("I see 2 user texts: [first question | second question]"),
            "{}",
            t2.text
        );
    }
    live.control.shutdown();

    // 3. Fork at the end of turn 1: must not see turn 2.
    let child_id = uuid::Uuid::new_v4().to_string();
    let prompt = burrow_protocol::fork_prompt(
        &reply.markdown[..10.min(reply.markdown.len())],
        "what about this?",
    );
    let mut live = a
        .fork(
            &r.cwd,
            &root_id,
            &fork_at,
            opts(&r, "auto", Some(child_id.clone())),
        )
        .await
        .unwrap();
    let t3 = run_turn(&mut live, &prompt, None).await;
    assert_eq!(t3.session_id.as_deref(), Some(child_id.as_str()));
    if r.echo_replies {
        assert!(
            t3.text.contains("I see 2 user texts: [first question | >"),
            "{}",
            t3.text
        );
        assert!(
            !t3.text.contains("second question"),
            "fork leaked a later turn: {}",
            t3.text
        );
    }
    live.control.shutdown();
    // The fork's file holds the copied prefix with the same uuids, then ours.
    let child = a.read_session(&child_id, Some(&r.cwd)).await.unwrap();
    let own = child
        .messages_after(Some(&fork_at))
        .expect("fork point uuid preserved in the fork");
    assert!(own.first().unwrap().markdown.starts_with("> "), "{own:?}");
    assert!(child.get(&reply.uuid).is_some());

    // 4. Permission round-trip over stdio.
    if let Some(p) = &r.tool_prompt {
        let mut live = a
            .start(
                &r.cwd,
                opts(&r, "default", Some(uuid::Uuid::new_v4().to_string())),
            )
            .await
            .unwrap();
        let t = run_turn(
            &mut live,
            p,
            Some(PermissionAnswer::Allow {
                updated_input: serde_json::json!({"command": "touch made.txt", "description": "x"}),
            }),
        )
        .await;
        assert_eq!(t.permission_requests.len(), 1);
        assert_eq!(t.permission_requests[0].1, "Bash");
        assert!(!t.is_error);
        live.control.shutdown();
    }

    // 5. Interrupt mid-stream; the process survives and takes another turn.
    if let Some(p) = &r.slow_prompt {
        let mut live = a
            .start(
                &r.cwd,
                opts(&r, "auto", Some(uuid::Uuid::new_v4().to_string())),
            )
            .await
            .unwrap();
        live.control.send_user(p).unwrap();
        let mut deltas = 0;
        let interrupted = loop {
            match tokio::time::timeout(Duration::from_secs(60), live.events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                AgentEvent::TextDelta { .. } => {
                    deltas += 1;
                    if deltas == 3 {
                        live.control.interrupt().unwrap();
                    }
                }
                AgentEvent::TurnComplete { is_error, .. } => break is_error,
                AgentEvent::Exited { stderr_tail, .. } => panic!("exited: {stderr_tail}"),
                _ => {}
            }
        };
        assert!(interrupted, "an interrupted turn ends with is_error");
        let t = run_turn(&mut live, "after interrupt", None).await;
        assert!(!t.is_error);
        live.control.shutdown();
    }

    // 6. The import browser sees the sessions.
    let list = a.list_sessions().await.unwrap();
    assert!(list.iter().any(|s| s.session_id == root_id));
    assert!(list.iter().any(|s| s.session_id == child_id));
}

#[tokio::test]
async fn fake_claude_scenario() {
    scenario(fake_rig()).await;
}

#[tokio::test]
async fn real_claude_scenario() {
    match real_rig() {
        Some(r) => scenario(r).await,
        None => eprintln!("skipped: set BURROW_REAL_CLAUDE=mock|login"),
    }
}

/// Like the real API's, fake-claude's message, request and tool use ids are
/// never reused, also not by a later process resuming the session: a reused
/// message id makes a client take a streamed block for one it already has.
#[tokio::test]
async fn fake_claude_never_reuses_api_ids() {
    let r = fake_rig();
    let id = uuid::Uuid::new_v4().to_string();
    let mut live = r
        .adapter
        .start(&r.cwd, opts(&r, "auto", Some(id.clone())))
        .await
        .unwrap();
    run_turn(&mut live, "one [[tool:true]]", None).await;
    live.control.shutdown();
    for prompt in ["two [[tool:true]]", "three"] {
        let mut live = r
            .adapter
            .resume(&r.cwd, &id, opts(&r, "auto", None))
            .await
            .unwrap();
        assert!(!run_turn(&mut live, prompt, None).await.is_error);
        live.control.shutdown();
    }
    let path = r
        .adapter
        .list_sessions()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == id)
        .unwrap()
        .path;
    // Each block of an API message is written once; a request and a tool
    // use belong to one API message each.
    let mut blocks = std::collections::HashSet::new();
    let mut requests = std::collections::HashMap::new();
    let mut tools = std::collections::HashMap::new();
    for line in std::fs::read_to_string(&path).unwrap().lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if v["type"] != "assistant" {
            continue;
        }
        let msg = v["message"]["id"].as_str().unwrap().to_string();
        let block = (msg.clone(), v["apiBlockIndex"].as_u64().unwrap());
        assert!(blocks.insert(block), "{msg} block written twice: {line}");
        let req = v["requestId"].as_str().unwrap().to_string();
        assert_eq!(requests.entry(req).or_insert_with(|| msg.clone()), &msg);
        for b in v["message"]["content"].as_array().unwrap() {
            if b["type"] == "tool_use" {
                let tool = b["id"].as_str().unwrap().to_string();
                assert_eq!(tools.entry(tool).or_insert_with(|| msg.clone()), &msg);
            }
        }
    }
    // Two API messages in each of the turns with a tool, one in the last.
    assert_eq!(requests.len(), 5, "{requests:?}");
    assert_eq!(tools.len(), 2, "{tools:?}");
}

#[tokio::test]
async fn fake_claude_reports_bad_fork_point() {
    let r = fake_rig();
    let id = uuid::Uuid::new_v4().to_string();
    let mut live = r
        .adapter
        .start(&r.cwd, opts(&r, "auto", Some(id.clone())))
        .await
        .unwrap();
    run_turn(&mut live, "hi", None).await;
    live.control.shutdown();
    let mut live = r
        .adapter
        .fork(&r.cwd, &id, "no-such-uuid", opts(&r, "auto", None))
        .await
        .unwrap();
    live.control.send_user("x").ok();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), live.events.recv())
            .await
            .unwrap()
        {
            Some(AgentEvent::Exited { code, stderr_tail }) => {
                assert_eq!(code, Some(1));
                assert!(stderr_tail.contains("No message found"), "{stderr_tail}");
                break;
            }
            Some(_) => {}
            None => panic!("no Exited event"),
        }
    }
}

/// Collects events until the turn ends; steers `text` in once `when` holds
/// for an event (with the events so far).
async fn steered_turn(
    live: &mut LiveSession,
    text: &str,
    when: impl Fn(&AgentEvent) -> bool,
) -> Vec<AgentEvent> {
    let mut evs = Vec::new();
    let mut steered = false;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(120), live.events.recv())
            .await
            .expect("turn timed out")
            .expect("event stream ended");
        let now = !steered && when(&ev);
        let done = matches!(ev, AgentEvent::TurnComplete { .. });
        evs.push(ev);
        if now {
            steered = true;
            live.control
                .steer(&burrow_adapter::Prompt::text(text))
                .await
                .unwrap();
        }
        if done {
            assert!(steered, "the turn ended first: {evs:#?}");
            // A turn of the steered message's own would show up now.
            if let Ok(Some(ev)) =
                tokio::time::timeout(Duration::from_secs(3), live.events.recv()).await
            {
                assert!(
                    !matches!(
                        ev,
                        AgentEvent::TurnStarted | AgentEvent::TurnComplete { .. }
                    ),
                    "another turn: {ev:?}"
                );
            }
            return evs;
        }
    }
}

fn deltas(evs: &[AgentEvent]) -> String {
    evs.iter()
        .filter_map(|e| match e {
            AgentEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Steering on the real `claude`: a message written during a tool call
/// joins the turn; one written during the final reply gets a turn of its
/// own, which the adapter folds into the running one. Either way one turn,
/// whose last reply follows it.
#[tokio::test]
async fn real_claude_steering() {
    if std::env::var("BURROW_REAL_CLAUDE").ok().as_deref() != Some("login") {
        eprintln!("skipped: set BURROW_REAL_CLAUDE=login");
        return;
    }
    let r = real_rig().unwrap();
    let sid = uuid::Uuid::new_v4().to_string();
    let mut live = r
        .adapter
        .start(&r.cwd, opts(&r, "bypassPermissions", Some(sid.clone())))
        .await
        .unwrap();
    assert!(live.control.can_steer());
    live.control
        .send_user("Run the shell command `sleep 6` with your Bash tool (and nothing else), then reply with one short sentence saying it finished.")
        .unwrap();
    let evs = steered_turn(
        &mut live,
        "Also: end your reply with the word PINEAPPLE.",
        |e| matches!(e, AgentEvent::ToolUse { .. }),
    )
    .await;
    assert!(deltas(&evs).contains("PINEAPPLE"), "{evs:#?}");

    live.control
        .send_user("Write a 300-word story about a lighthouse. Use no tools.")
        .unwrap();
    let evs = steered_turn(&mut live, "Then add one line: the word MANGO.", |e| {
        matches!(e, AgentEvent::TextDelta { .. })
    })
    .await;
    assert!(deltas(&evs).contains("MANGO"), "{evs:#?}");
    live.control.shutdown();

    let path = r.adapter.session_path(&r.cwd, &sid);
    let parsed = r.adapter.read_session(&sid, Some(&r.cwd)).await;
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir_all(path.with_extension(""));
    let _ = std::fs::remove_dir(path.parent().unwrap().join("memory"));
    let _ = std::fs::remove_dir(path.parent().unwrap());
    let msgs = parsed.unwrap().messages_after(None).unwrap();
    let prompts: Vec<&str> = msgs
        .iter()
        .filter(|m| m.role == burrow_protocol::Role::User && m.kind == MessageKind::Text)
        .map(|m| m.markdown.as_str())
        .collect();
    assert_eq!(prompts.len(), 4, "{prompts:?}");
    assert!(
        prompts[1].contains("PINEAPPLE") && prompts[3].contains("MANGO"),
        "{prompts:?}"
    );
}
