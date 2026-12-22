//! One `claude -p` child process: a writer task owns stdin, a reader task
//! parses stdout into events, a supervisor reaps the child and emits
//! `Exited` after the last stdout event.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::stream::{self, StreamParser};
use crate::{AgentEvent, LiveSession, PermissionAnswer, Prompt, SessionControl};

const STDERR_TAIL_LINES: usize = 30;
/// How long after a steered turn's `result` a turn of the steered
/// message's own may still start (`claude` starts it at once).
const STEER_FOLLOW: Duration = Duration::from_millis(1000);

/// Folds the turn `claude` gives a steered message of its own (when it
/// came too late to join: during the final reply) into the turn it was
/// steered into, so that Burrow sees one turn, as it does when the message
/// joins. After a steered turn's `TurnComplete`, the events wait up to
/// [`STEER_FOLLOW`] for a `TurnStarted`: if one comes, both are dropped.
#[derive(Default)]
struct TurnFold {
    /// The held `TurnComplete` and the events after it, with the deadline.
    held: Option<(Vec<AgentEvent>, tokio::time::Instant)>,
}

impl TurnFold {
    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.held.as_ref().map(|(_, at)| *at)
    }

    /// The events to pass on now, for `ev`.
    fn event(&mut self, ev: AgentEvent, steered: &AtomicBool) -> Vec<AgentEvent> {
        if let Some((held, _)) = self.held.as_mut() {
            if matches!(ev, AgentEvent::TurnStarted) {
                // The steered message's own turn: the turn goes on.
                let (mut held, _) = self.held.take().unwrap();
                held.remove(0);
                return held;
            }
            held.push(ev);
            return Vec::new();
        }
        if matches!(ev, AgentEvent::TurnComplete { .. }) && steered.swap(false, Ordering::Relaxed) {
            self.held = Some((vec![ev], tokio::time::Instant::now() + STEER_FOLLOW));
            return Vec::new();
        }
        vec![ev]
    }

    /// No turn followed: what was held, in order.
    fn expire(&mut self) -> Vec<AgentEvent> {
        self.held.take().map(|(h, _)| h).unwrap_or_default()
    }
}

pub struct ProcessControl {
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    session_id: Mutex<String>,
    next_req: AtomicU64,
    /// A message was steered into the running turn (see [`TurnFold`]).
    steered: AtomicBool,
}

impl ProcessControl {
    /// A fresh id for a live option change (the parser reports answers to
    /// these by their prefix).
    fn option_request_id(&self) -> String {
        let n = self.next_req.fetch_add(1, Ordering::Relaxed);
        format!("{}{n}", stream::OPTION_REQUEST_PREFIX)
    }

    fn write(&self, v: Value) -> anyhow::Result<()> {
        let guard = self.stdin_tx.lock().unwrap();
        let tx = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("session process is shut down"))?;
        tx.send(v)
            .map_err(|_| anyhow::anyhow!("session process has exited"))
    }
}

impl SessionControl for ProcessControl {
    fn send_user(&self, text: &str) -> anyhow::Result<()> {
        let sid = self.session_id.lock().unwrap().clone();
        self.write(stream::user_message(text, &sid))
    }

    fn send_prompt(&self, prompt: &Prompt) -> anyhow::Result<()> {
        let sid = self.session_id.lock().unwrap().clone();
        self.write(stream::prompt_message(prompt, &sid))
    }

    fn can_steer(&self) -> bool {
        true
    }

    /// A user message written while a turn runs joins it at the next step
    /// (after a tool result), as one typed in the terminal does: the
    /// session records it as a `queued_command` attachment, and the model
    /// sees it as "The user sent a new message while you were working".
    /// Sent while the final reply streams, it gets a turn of its own right
    /// after (verified on 2.1.353).
    fn steer<'a>(&'a self, prompt: &'a Prompt) -> crate::Steering<'a> {
        Box::pin(async move {
            self.steered.store(true, Ordering::Relaxed);
            self.send_prompt(prompt)
        })
    }

    fn interrupt(&self) -> anyhow::Result<()> {
        let n = self.next_req.fetch_add(1, Ordering::Relaxed);
        self.write(stream::interrupt_request(&format!("burrow-int-{n}")))
    }

    fn answer_permission(&self, request_id: &str, answer: PermissionAnswer) -> anyhow::Result<()> {
        self.write(stream::permission_response(request_id, &answer))
    }

    fn stop_task(&self, task: &str) -> anyhow::Result<()> {
        let n = self.next_req.fetch_add(1, Ordering::Relaxed);
        self.write(stream::stop_task_request(&format!("burrow-stop-{n}"), task))
    }

    fn set_model(&self, model: &str) -> anyhow::Result<String> {
        let id = self.option_request_id();
        self.write(stream::set_model_request(&id, model))?;
        Ok(id)
    }

    fn apply_settings(&self, settings: Value) -> anyhow::Result<String> {
        let id = self.option_request_id();
        self.write(stream::apply_settings_request(&id, settings))?;
        Ok(id)
    }

    fn set_permission_mode(&self, mode: &str) -> anyhow::Result<Vec<String>> {
        let id = self.option_request_id();
        self.write(stream::set_permission_mode_request(&id, mode))?;
        Ok(vec![id])
    }

    fn rewind(&self, target: &str, last_seen: Option<&str>) -> anyhow::Result<String> {
        let n = self.next_req.fetch_add(1, Ordering::Relaxed);
        let id = format!("{}{n}", stream::REWIND_REQUEST_PREFIX);
        self.write(stream::rewind_request(&id, target, last_seen))?;
        Ok(id)
    }

    fn shutdown(&self) {
        // Closing stdin makes `claude -p` finish and exit; the supervisor kills
        // it if it hasn't after a grace period.
        self.stdin_tx.lock().unwrap().take();
        if let Some(k) = self.kill_tx.lock().unwrap().take() {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = k.send(());
            });
        }
    }
}

pub fn spawn(mut cmd: tokio::process::Command, session_id: String) -> anyhow::Result<LiveSession> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to start claude: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Value>();
    let (kill_tx, kill_rx) = oneshot::channel::<()>();

    // Writer: one JSON object per line.
    tokio::spawn(async move {
        while let Some(v) = stdin_rx.recv().await {
            let mut line = v.to_string();
            line.push('\n');
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        // Channel closed (shutdown) or pipe broken: drop stdin → EOF.
    });

    // Stderr tail, for error reports.
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let tail_w = tail.clone();
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            tracing::debug!(target: "claude::stderr", "{l}");
            let mut t = tail_w.lock().unwrap();
            if t.len() == STDERR_TAIL_LINES {
                t.pop_front();
            }
            t.push_back(l);
        }
    });

    let control = Arc::new(ProcessControl {
        stdin_tx: Mutex::new(Some(stdin_tx.clone())),
        kill_tx: Mutex::new(Some(kill_tx)),
        session_id: Mutex::new(session_id.clone()),
        next_req: AtomicU64::new(1),
        steered: AtomicBool::new(false),
    });

    // Reader.
    let ev_tx_r = ev_tx.clone();
    let control_r = control.clone();
    let reader = tokio::spawn(async move {
        let mut parser = StreamParser::new();
        let mut lines = BufReader::new(stdout).lines();
        let mut fold = TurnFold::default();
        loop {
            let line = match fold.deadline() {
                Some(at) => match tokio::time::timeout_at(at, lines.next_line()).await {
                    Ok(l) => l,
                    Err(_) => {
                        for ev in fold.expire() {
                            let _ = ev_tx_r.send(ev);
                        }
                        continue;
                    }
                },
                None => lines.next_line().await,
            };
            let Ok(Some(l)) = line else { break };
            let parsed = parser.parse_line(&l);
            if let Some(reply) = parsed.reply {
                let _ = stdin_tx.send(reply);
            }
            for ev in parsed.events {
                if let AgentEvent::SessionIdAssigned { session_id, .. } = &ev {
                    *control_r.session_id.lock().unwrap() = session_id.clone();
                }
                for ev in fold.event(ev, &control_r.steered) {
                    let _ = ev_tx_r.send(ev);
                }
            }
        }
        for ev in fold.expire() {
            let _ = ev_tx_r.send(ev);
        }
    });

    // Supervisor.
    tokio::spawn(async move {
        let status = tokio::select! {
            s = child.wait() => s.ok(),
            _ = kill_rx => {
                let _ = child.start_kill();
                child.wait().await.ok()
            }
        };
        let _ = reader.await;
        let _ = tokio::time::timeout(Duration::from_millis(500), stderr_task).await;
        let stderr_tail = tail
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let _ = ev_tx.send(AgentEvent::Exited {
            code: status.and_then(|s| s.code()),
            stderr_tail,
        });
    });

    Ok(LiveSession {
        session_id,
        control,
        events: ev_rx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete() -> AgentEvent {
        AgentEvent::TurnComplete {
            is_error: false,
            subtype: "success".into(),
            result: None,
            cost_usd: None,
        }
    }

    #[tokio::test]
    async fn a_steered_messages_own_turn_folds_into_the_turn() {
        let mut f = TurnFold::default();
        let steered = AtomicBool::new(false);
        // Not steered: passed on.
        assert_eq!(f.event(complete(), &steered), [complete()]);
        assert!(f.deadline().is_none());
        // Steered: held, with what follows, until a turn starts...
        steered.store(true, Ordering::Relaxed);
        assert!(f.event(complete(), &steered).is_empty());
        assert!(f.deadline().is_some());
        let mode = AgentEvent::PermissionModeReported {
            mode: "default".into(),
        };
        assert!(f.event(mode.clone(), &steered).is_empty());
        // ...which drops both.
        assert_eq!(
            f.event(AgentEvent::TurnStarted, &steered),
            vec![mode.clone()]
        );
        assert!(f.deadline().is_none());
        // The folded turn's own end is passed on.
        assert_eq!(f.event(complete(), &steered), [complete()]);
        // No turn follows: what was held goes out in order.
        steered.store(true, Ordering::Relaxed);
        assert!(f.event(complete(), &steered).is_empty());
        assert!(f.event(mode.clone(), &steered).is_empty());
        assert_eq!(f.expire(), [complete(), mode]);
        assert!(f.expire().is_empty());
    }
}
