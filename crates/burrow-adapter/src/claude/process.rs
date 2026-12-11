//! One `claude -p` child process: a writer task owns stdin, a reader task
//! parses stdout into events, a supervisor reaps the child and emits
//! `Exited` after the last stdout event.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::stream::{self, StreamParser};
use crate::{AgentEvent, LiveSession, PermissionAnswer, Prompt, SessionControl};

const STDERR_TAIL_LINES: usize = 30;

pub struct ProcessControl {
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    session_id: Mutex<String>,
    next_req: AtomicU64,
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

    fn interrupt(&self) -> anyhow::Result<()> {
        let n = self.next_req.fetch_add(1, Ordering::Relaxed);
        self.write(stream::interrupt_request(&format!("burrow-int-{n}")))
    }

    fn answer_permission(&self, request_id: &str, answer: PermissionAnswer) -> anyhow::Result<()> {
        self.write(stream::permission_response(request_id, &answer))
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
    });

    // Reader.
    let ev_tx_r = ev_tx.clone();
    let control_r = control.clone();
    let reader = tokio::spawn(async move {
        let mut parser = StreamParser::new();
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            let parsed = parser.parse_line(&l);
            if let Some(reply) = parsed.reply {
                let _ = stdin_tx.send(reply);
            }
            for ev in parsed.events {
                if let AgentEvent::SessionIdAssigned { session_id, .. } = &ev {
                    *control_r.session_id.lock().unwrap() = session_id.clone();
                }
                let _ = ev_tx_r.send(ev);
            }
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
