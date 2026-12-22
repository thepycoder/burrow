//! Live test of the OpenCode adapter's reasoning levels against the real
//! `opencode acp`: a new session on a model with variants takes Burrow's
//! level, a model change (which drops OpenCode back to "default") gets it
//! again, and the levels the model offers are reported.
//!
//! Skipped unless `BURROW_REAL_OPENCODE=1`. It runs no turns (no usage),
//! on `BURROW_OPENCODE_EFFORT_MODELS` (two `provider/model` ids with an
//! `high` variant, comma-separated; default Claude Opus 5.5 and Fable 5.2
//! via GitHub Copilot), and deletes the session it made. `BURROW_OPENCODE_BIN`
//! picks the binary.

use std::time::Duration;

use burrow_adapter::opencode::{OpencodeAdapter, OpencodeConfig};
use burrow_adapter::{AgentAdapter, AgentEvent, Launch, LiveSession, RunOpts};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Events until `pred` matches one (returned), or a timeout.
async fn until(live: &mut LiveSession, pred: impl Fn(&AgentEvent) -> bool) -> AgentEvent {
    tokio::time::timeout(Duration::from_secs(90), async {
        while let Some(ev) = live.events.recv().await {
            assert!(
                !matches!(ev, AgentEvent::Error { .. }),
                "agent error: {ev:?}"
            );
            if pred(&ev) {
                return ev;
            }
        }
        panic!("the process ended");
    })
    .await
    .expect("timed out")
}

/// The `effort` option's current value of saved session `id`, as a fresh
/// `opencode acp` loads it.
async fn saved_effort(bin: &std::path::Path, cwd: &std::path::Path, id: &str) -> Option<String> {
    let mut child = tokio::process::Command::new(bin)
        .arg("acp")
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let calls = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1, "clientCapabilities": {}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/load", "params": {"sessionId": id, "cwd": cwd, "mcpServers": []}}),
    ];
    let mut answer = Value::Null;
    for c in calls {
        stdin.write_all(format!("{c}\n").as_bytes()).await.unwrap();
        answer = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(l) = lines.next_line().await.unwrap() {
                let v: Value = serde_json::from_str(&l).unwrap_or_default();
                if v.get("id") == c.get("id") {
                    return v;
                }
            }
            panic!("opencode acp ended");
        })
        .await
        .expect("no answer");
    }
    answer["result"]["configOptions"]
        .as_array()?
        .iter()
        .find(|o| o["id"] == "effort")?["currentValue"]
        .as_str()
        .map(str::to_string)
}

#[tokio::test]
async fn effort_is_set_and_kept_across_model_changes() {
    if std::env::var("BURROW_REAL_OPENCODE").as_deref() != Ok("1") {
        eprintln!("skipped: set BURROW_REAL_OPENCODE=1");
        return;
    }
    let models = std::env::var("BURROW_OPENCODE_EFFORT_MODELS").unwrap_or_else(|_| {
        "github-copilot/claude-opus-5.5,github-copilot/claude-fable-5.2".into()
    });
    let (first, second) = models.split_once(',').expect("two models");
    let cfg = OpencodeConfig::default();
    let bin = cfg.bin.clone();
    let adapter = OpencodeAdapter::new(cfg);
    let dir = tempfile::tempdir().unwrap();
    let mut live = adapter
        .launch(
            dir.path(),
            Launch::New,
            RunOpts {
                model: Some(first.into()),
                effort: Some("high".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let id = match until(&mut live, |e| {
        matches!(e, AgentEvent::SessionIdAssigned { .. })
    })
    .await
    {
        AgentEvent::SessionIdAssigned { session_id, .. } => session_id,
        _ => unreachable!(),
    };
    let levels = match until(
        &mut live,
        |e| matches!(e, AgentEvent::EffortsReported { levels } if !levels.is_empty()),
    )
    .await
    {
        AgentEvent::EffortsReported { levels } => levels,
        _ => unreachable!(),
    };
    assert!(levels.iter().any(|l| l == "high"), "{levels:?}");
    assert!(!levels.iter().any(|l| l == "default"), "{levels:?}");

    // A model change drops OpenCode to "default"; Burrow sets it again.
    let req = live.control.set_model(second).unwrap();
    let answer = until(
        &mut live,
        |e| matches!(e, AgentEvent::OptionAnswered { request_id, .. } if *request_id == req),
    )
    .await;
    assert!(
        matches!(answer, AgentEvent::OptionAnswered { error: None, .. }),
        "{answer:?}"
    );
    // The re-set isn't awaited: give it a moment.
    tokio::time::sleep(Duration::from_secs(2)).await;
    live.control.shutdown();
    let effort = saved_effort(&bin, dir.path(), &id).await;

    // Back to the model's default, live.
    let mut live = adapter
        .launch(
            dir.path(),
            Launch::Resume {
                session_id: id.clone(),
            },
            RunOpts::default(),
        )
        .await
        .unwrap();
    let req = live
        .control
        .apply_settings(json!({"effortLevel": null}))
        .unwrap();
    let answer = until(
        &mut live,
        |e| matches!(e, AgentEvent::OptionAnswered { request_id, .. } if *request_id == req),
    )
    .await;
    live.control.shutdown();
    let reset = saved_effort(&bin, dir.path(), &id).await;

    let _ = std::process::Command::new(&bin)
        .args(["session", "delete", "--standalone", &id])
        .current_dir(std::env::temp_dir())
        .output();
    assert_eq!(effort.as_deref(), Some("high"));
    assert!(
        matches!(answer, AgentEvent::OptionAnswered { error: None, .. }),
        "{answer:?}"
    );
    assert_eq!(reset.as_deref(), Some("default"));
}

/// The model probe lists each model's levels and the model new sessions
/// start on, and leaves that default as it found it (OpenCode opens new
/// sessions on the model a session last used).
#[tokio::test]
async fn the_probe_lists_levels_and_keeps_the_default() {
    if std::env::var("BURROW_REAL_OPENCODE").as_deref() != Ok("1") {
        eprintln!("skipped: set BURROW_REAL_OPENCODE=1");
        return;
    }
    let mut cfg = OpencodeConfig::default();
    if let Ok(bin) = std::env::var("BURROW_OPENCODE_BIN") {
        cfg.bin = bin.into();
    }
    let default_of = |a: &OpencodeAdapter| {
        let models = a.models().borrow().clone();
        let defaults: Vec<String> = models
            .iter()
            .filter(|m| m.default)
            .map(|m| m.id.clone())
            .collect();
        assert_eq!(defaults.len(), 1, "one default model: {defaults:?}");
        let with = models.iter().filter(|m| !m.efforts.is_empty()).count();
        eprintln!(
            "{} models, {with} with levels, default {}",
            models.len(),
            defaults[0]
        );
        assert!(with > 0, "no model has levels");
        defaults[0].clone()
    };
    let first = OpencodeAdapter::new(cfg.clone());
    first.probe_models().await.expect("probe");
    let before = default_of(&first);
    // Its throwaway session deletes itself once the process has gone.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let second = OpencodeAdapter::new(cfg);
    second.probe_models().await.expect("probe");
    assert_eq!(default_of(&second), before, "the probe changed the default");
}
