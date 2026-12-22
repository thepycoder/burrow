//! Live test of the question forms (`elicitation/create` → Burrow's
//! questions card → `accept`) against the real ACP CLIs: one short turn
//! each, asking the agent to ask a multiple-choice question, answering it
//! with the card's shape (`updated_input.answers`), and checking the reply
//! names the pick. The sessions are deleted afterwards.
//!
//! Each is skipped unless its variable is set: `BURROW_REAL_AGY=1`
//! (`gemini-4-neon`, low thinking), `BURROW_REAL_OPENCODE=1` (OpenCode's own
//! default model), `BURROW_REAL_COPILOT=1` (`BURROW_COPILOT_SMOKE_MODEL`,
//! default `claude-haiku-5.5`).

use std::time::Duration;

use burrow_adapter::antigravity::{AntigravityAdapter, AntigravityConfig};
use burrow_adapter::copilot::{CopilotAdapter, CopilotConfig};
use burrow_adapter::opencode::{OpencodeAdapter, OpencodeConfig};
use burrow_adapter::{AgentAdapter, AgentEvent, LiveSession, PermissionAnswer, RunOpts};

const PROMPT: &str = "Use your tool for asking the user questions (not plain text) to ask me exactly one multiple-choice question: which colour I like, with the options Red, Green and Blue. Then reply with one short sentence naming the colour I picked.";

/// Runs the turn, answering the questions card with each question's second
/// option (other permission requests are allowed). Returns the picks and
/// the reply.
async fn ask(live: &mut LiveSession) -> (Vec<String>, String) {
    live.control.send_user(PROMPT).unwrap();
    let mut picks = Vec::new();
    let mut reply = String::new();
    let mut events = Vec::new();
    let r = tokio::time::timeout(Duration::from_secs(300), async {
        while let Some(ev) = live.events.recv().await {
            match &ev {
                AgentEvent::PermissionRequest {
                    request_id,
                    tool,
                    input,
                    ..
                } => {
                    let mut answer = input.clone();
                    if tool == "AskUserQuestion" {
                        let mut answers = serde_json::Map::new();
                        for q in input["questions"].as_array().unwrap() {
                            let label = q["options"][1]["label"].as_str().unwrap().to_string();
                            answers.insert(
                                q["question"].as_str().unwrap().into(),
                                label.clone().into(),
                            );
                            picks.push(label);
                        }
                        answer["answers"] = answers.into();
                    }
                    live.control
                        .answer_permission(
                            request_id,
                            PermissionAnswer::Allow {
                                updated_input: answer,
                            },
                        )
                        .unwrap();
                }
                AgentEvent::TextDelta { text, .. } => reply.push_str(text),
                _ => {}
            }
            let done = matches!(
                ev,
                AgentEvent::TurnComplete { .. } | AgentEvent::Exited { .. }
            );
            events.push(ev);
            if done {
                return;
            }
        }
    })
    .await;
    assert!(r.is_ok(), "turn timed out: {events:#?}");
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::TurnComplete {
                is_error: false,
                ..
            })
        ),
        "{events:#?}"
    );
    (picks, reply)
}

fn named(picks: &[String], reply: &str) {
    assert_eq!(picks.len(), 1, "one question card: {picks:?} / {reply}");
    assert!(
        reply.to_lowercase().contains(&picks[0].to_lowercase()),
        "the reply names {:?}: {reply}",
        picks[0]
    );
}

#[tokio::test]
async fn real_agy_question_form() {
    if std::env::var("BURROW_REAL_AGY").ok().as_deref() != Some("1") {
        eprintln!("skipped: set BURROW_REAL_AGY=1");
        return;
    }
    let adapter = AntigravityAdapter::new(AntigravityConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let opts = RunOpts {
        model: Some("gemini-4-neon".into()),
        effort: Some("low".into()),
        ..Default::default()
    };
    let mut live = adapter.start(tmp.path(), opts).await.unwrap();
    let sid = live.session_id.clone();
    let (picks, reply) = ask(&mut live).await;
    drop(live);
    let _ = std::process::Command::new(&adapter.cfg.bin)
        .args(["conversations", "clean", "--yes", &sid])
        .output();
    let _ = std::fs::remove_dir_all(adapter.brain_dir().join(&sid));
    named(&picks, &reply);
}

#[tokio::test]
async fn real_opencode_question_form() {
    if std::env::var("BURROW_REAL_OPENCODE").ok().as_deref() != Some("1") {
        eprintln!("skipped: set BURROW_REAL_OPENCODE=1");
        return;
    }
    let adapter = OpencodeAdapter::new(OpencodeConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let mut live = adapter.start(tmp.path(), RunOpts::default()).await.unwrap();
    let (picks, reply) = ask(&mut live).await;
    let sid = live.session_id.clone();
    drop(live);
    let _ = std::process::Command::new(&adapter.cfg.bin)
        .args(["session", "delete", "--standalone", &sid])
        .output();
    named(&picks, &reply);
}

#[tokio::test]
async fn real_copilot_question_form() {
    if std::env::var("BURROW_REAL_COPILOT").ok().as_deref() != Some("1") {
        eprintln!("skipped: set BURROW_REAL_COPILOT=1");
        return;
    }
    let model =
        std::env::var("BURROW_COPILOT_SMOKE_MODEL").unwrap_or_else(|_| "claude-haiku-5.5".into());
    let adapter = CopilotAdapter::new(CopilotConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let opts = RunOpts {
        model: Some(model),
        ..Default::default()
    };
    let mut live = adapter.start(tmp.path(), opts).await.unwrap();
    let (picks, reply) = ask(&mut live).await;
    let sid = live.session_id.clone();
    drop(live);
    if let Some(home) = dirs::home_dir() {
        let _ = std::fs::remove_dir_all(home.join(".copilot/session-state").join(&sid));
    }
    named(&picks, &reply);
}
