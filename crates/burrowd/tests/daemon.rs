//! Daemon integration tests over the WebSocket protocol, with fake-claude.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;

use burrow_protocol::{
    ClientEnvelope, ClientMsg, ErrorCode, Message, MessageKind, Role, ServerEvent, ServerMsg,
    Thread, ThreadState,
};
use burrowd::{Daemon, DaemonConfig};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as Ws;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Harness {
    addr: std::net::SocketAddr,
    token: String,
    cwd: PathBuf,
    data_dir: PathBuf,
    claude_dir: PathBuf,
    daemon: Daemon,
    server: tokio::task::JoinHandle<()>,
    _tmp: tempfile::TempDir,
}

fn daemon_config(data_dir: PathBuf, claude_dir: PathBuf) -> DaemonConfig {
    let mut cfg = DaemonConfig::new(data_dir);
    cfg.claude.bin = burrow_adapter::testing::fake_claude_bin();
    cfg.claude.config_dir = Some(claude_dir);
    cfg.claude.extra_env = vec![("FAKE_CLAUDE_DELAY_MS".into(), "1".into())];
    cfg.mcp_command = Some(PathBuf::from(env!("CARGO_BIN_EXE_burrowd")));
    cfg.reap_interval = Duration::from_millis(100);
    // Most tests count threads; `mirrors_claude_code_sessions` turns it on.
    cfg.mirror_sessions = false;
    cfg
}

async fn start_server(
    daemon: Daemon,
    token: String,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let _ = burrowd::server::serve(
            daemon,
            token,
            "127.0.0.1:0".parse().unwrap(),
            None,
            move |a| {
                let _ = tx.send(a);
            },
        )
        .await;
    });
    (rx.await.unwrap(), server)
}

impl Harness {
    async fn new() -> Self {
        Self::with_config(|_| {}).await
    }

    async fn with_config(tweak: impl FnOnce(&mut DaemonConfig)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("work");
        let data_dir = tmp.path().join("data");
        let claude_dir = tmp.path().join("claude");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(claude_dir.join("projects")).unwrap();
        let mut cfg = daemon_config(data_dir.clone(), claude_dir.clone());
        tweak(&mut cfg);
        let daemon = Daemon::start(cfg).await.unwrap();
        let token = "test-token".to_string();
        let (addr, server) = start_server(daemon.clone(), token.clone()).await;
        Harness {
            addr,
            token,
            cwd,
            data_dir,
            claude_dir,
            daemon,
            server,
            _tmp: tmp,
        }
    }

    /// Simulates a daemon restart on the same data dir.
    async fn restart(&mut self) {
        self.restart_with(|_| {}).await
    }

    async fn restart_with(&mut self, tweak: impl FnOnce(&mut DaemonConfig)) {
        self.server.abort();
        let mut cfg = daemon_config(self.data_dir.clone(), self.claude_dir.clone());
        tweak(&mut cfg);
        let daemon = Daemon::start(cfg).await.unwrap();
        let (addr, server) = start_server(daemon.clone(), self.token.clone()).await;
        self.addr = addr;
        self.server = server;
        self.daemon = daemon;
    }

    async fn client(&self) -> Client {
        let url = format!("ws://{}/ws?token={}", self.addr, self.token);
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut c = Client {
            ws,
            next_req: 1,
            pending: VecDeque::new(),
            seen: vec![],
            last_seq: 0,
            threads: Default::default(),
            transcripts: Default::default(),
            turns: Default::default(),
            turns_taken: Default::default(),
        };
        match c.recv().await {
            ServerEvent::Snapshot { .. } => {}
            other => panic!("expected snapshot first, got {other:?}"),
        }
        c
    }

    fn cwd(&self) -> String {
        self.cwd.display().to_string()
    }
}

struct Client {
    ws: WsStream,
    next_req: u64,
    pending: VecDeque<ServerEvent>,
    seen: Vec<ServerEvent>,
    last_seq: u64,
    /// Latest known state, updated from every event received.
    threads: std::collections::HashMap<String, Thread>,
    transcripts: std::collections::HashMap<String, Vec<Message>>,
    turns: std::collections::HashMap<String, Vec<bool>>,
    turns_taken: std::collections::HashMap<String, usize>,
}

impl Client {
    async fn recv(&mut self) -> ServerEvent {
        if let Some(e) = self.pending.pop_front() {
            return e;
        }
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(20), self.ws.next())
                .await
                .expect("timed out waiting for an event")
                .expect("socket closed")
                .unwrap();
            if let Ws::Text(t) = frame {
                let m: ServerMsg = serde_json::from_str(&t).unwrap();
                assert!(
                    m.seq > self.last_seq,
                    "seq must increase ({} after {})",
                    m.seq,
                    self.last_seq
                );
                self.last_seq = m.seq;
                self.observe(&m.event);
                self.seen.push(m.event.clone());
                return m.event;
            }
        }
    }

    async fn send(&mut self, msg: ClientMsg) -> u64 {
        let req = self.next_req;
        self.next_req += 1;
        let s = serde_json::to_string(&ClientEnvelope {
            req: Some(req),
            msg,
        })
        .unwrap();
        self.ws.send(Ws::Text(s.into())).await.unwrap();
        req
    }

    /// Sends and waits for the matching Ack/Uploaded/Error (other events
    /// are kept).
    async fn request(&mut self, msg: ClientMsg) -> ServerEvent {
        let req = self.send(msg).await;
        let mut skipped = VecDeque::new();
        let found = loop {
            let ev = self.recv().await;
            match &ev {
                ServerEvent::Ack { req: Some(r), .. }
                | ServerEvent::Uploaded { req: Some(r), .. }
                | ServerEvent::Error { req: Some(r), .. }
                    if *r == req =>
                {
                    break ev;
                }
                _ => skipped.push_back(ev),
            }
        };
        skipped.extend(self.pending.drain(..));
        self.pending = skipped;
        found
    }

    async fn ack_thread(&mut self, msg: ClientMsg) -> String {
        match self.request(msg).await {
            ServerEvent::Ack {
                thread: Some(t), ..
            } => t,
            other => panic!("expected Ack with thread, got {other:?}"),
        }
    }

    async fn wait_for(&mut self, pred: impl Fn(&ServerEvent) -> bool) -> ServerEvent {
        loop {
            let ev = self.recv().await;
            if pred(&ev) {
                return ev;
            }
        }
    }

    fn observe(&mut self, ev: &ServerEvent) {
        match ev {
            ServerEvent::Snapshot { threads, .. } => {
                for t in threads {
                    self.threads.insert(t.id.clone(), t.clone());
                }
            }
            ServerEvent::ThreadUpdated { thread } => {
                self.threads.insert(thread.id.clone(), thread.clone());
            }
            ServerEvent::Transcript { thread, messages } => {
                self.transcripts.insert(thread.clone(), messages.clone());
            }
            ServerEvent::MessagesAppended { thread, messages } => {
                self.transcripts
                    .entry(thread.clone())
                    .or_default()
                    .extend(messages.iter().cloned());
            }
            ServerEvent::TurnComplete { thread, is_error } => {
                self.turns
                    .entry(thread.clone())
                    .or_default()
                    .push(*is_error);
            }
            _ => {}
        }
    }

    /// Waits until the latest known state of `id` satisfies `pred`.
    async fn wait_thread(&mut self, id: &str, pred: impl Fn(&Thread) -> bool) -> Thread {
        loop {
            if let Some(t) = self.threads.get(id)
                && pred(t)
            {
                return t.clone();
            }
            self.recv().await;
        }
    }

    /// Waits for the next not-yet-consumed TurnComplete of `id`.
    async fn wait_turn(&mut self, id: &str) -> bool {
        loop {
            let taken = *self.turns_taken.get(id).unwrap_or(&0);
            if let Some(r) = self.turns.get(id).and_then(|v| v.get(taken)) {
                let r = *r;
                self.turns_taken.insert(id.to_string(), taken + 1);
                return r;
            }
            self.recv().await;
        }
    }

    /// Opens a thread and returns its latest transcript.
    async fn open(&mut self, id: &str) -> Vec<Message> {
        self.send(ClientMsg::OpenThread { thread: id.into() }).await;
        // The direct reply is followed by this Ack: by then the model holds
        // the newest view.
        self.request(ClientMsg::CloseThread { thread: "-".into() })
            .await;
        self.transcripts.get(id).cloned().unwrap_or_default()
    }

    async fn pending_permission(&mut self, id: &str) -> burrow_protocol::PermissionRequest {
        self.wait_thread(id, |t| t.pending.is_some())
            .await
            .pending
            .unwrap()
    }

    async fn snapshot(&mut self) -> (Vec<Thread>, Vec<String>) {
        self.send(ClientMsg::ListTrees).await;
        match self
            .wait_for(|e| matches!(e, ServerEvent::Snapshot { .. }))
            .await
        {
            ServerEvent::Snapshot {
                threads, active, ..
            } => (threads, active),
            _ => unreachable!(),
        }
    }
}

fn assistant_text(msgs: &[Message]) -> Vec<&str> {
    msgs.iter()
        .filter(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .map(|m| m.markdown.as_str())
        .collect()
}

fn fork_msg(parent: &str, m: &Message, needle: &str, question: &str) -> ClientMsg {
    let start = m
        .markdown
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not in {:?}", m.markdown));
    ClientMsg::Fork {
        parent: parent.into(),
        message_uuid: m.uuid.clone(),
        start,
        end: start + needle.len(),
        quote: needle.into(),
        prefix: String::new(),
        suffix: String::new(),
        text: question.into(),
    }
}

async fn new_root(c: &mut Client, h: &Harness, text: &str, mode: &str) -> String {
    c.ack_thread(ClientMsg::NewSession {
        cwd: h.cwd(),
        text: text.into(),
        model: None,
        effort: None,
        permission_mode: Some(mode.into()),
        ultracode: false,
        backend: None,
    })
    .await
}

/// Sessions name their agent: an unknown one is refused, and Copilot only
/// runs when the daemon has that backend (test daemons don't). The
/// snapshot then offers no Copilot.
#[tokio::test]
async fn backends_are_checked() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let new = |backend: &str| ClientMsg::NewSession {
        cwd: h.cwd(),
        text: "hi".into(),
        model: None,
        effort: None,
        permission_mode: None,
        ultracode: false,
        backend: Some(backend.into()),
    };
    match c.request(new("codex")).await {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected an error, got {other:?}"),
    }
    match c.request(new("copilot")).await {
        ServerEvent::Error { code, message, .. } => {
            assert_eq!(code, ErrorCode::Backend);
            assert!(message.contains("Copilot"), "{message}");
        }
        other => panic!("expected an error, got {other:?}"),
    }
    let id = c.ack_thread(new("claude")).await;
    let t = h.daemon.thread(&id).unwrap();
    assert_eq!(t.backend, "claude");
    assert!(!t.session_id.is_empty(), "Claude's id is assigned up front");
    let ServerEvent::Snapshot { features, .. } = h.daemon.snapshot() else {
        panic!()
    };
    assert!(!features.iter().any(|f| f == "copilot"));
}

#[tokio::test]
async fn token_is_required() {
    let h = Harness::new().await;
    let url = format!("ws://{}/ws?token=wrong", h.addr);
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
    let url = format!("ws://{}/ws", h.addr);
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
}

#[tokio::test]
async fn new_session_fork_and_views() {
    let h = Harness::new().await;
    let mut c = h.client().await;

    // Root session, streamed.
    let root = new_root(
        &mut c,
        &h,
        "Review this PR [[reply:Main points: the parser is fragile and the tests are thin.]]",
        "auto",
    )
    .await;
    let ev = c
        .wait_for(|e| matches!(e, ServerEvent::Delta { thread, .. } if *thread == root))
        .await;
    assert!(matches!(ev, ServerEvent::Delta { .. }));
    assert!(!c.wait_turn(&root).await);
    let t = c.wait_thread(&root, |t| t.state == ThreadState::Idle).await;
    assert!(t.unread, "finished threads are unread until opened");
    assert!(t.color.is_some(), "colour assigned on first completion");
    assert_eq!(
        t.last_answer_line.as_deref(),
        Some("Main points: the parser is fragile and the tests are thin.")
    );

    let msgs = c.open(&root).await;
    let reply = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap()
        .clone();
    assert!(reply.is_anchorable());
    assert!(
        reply.api_id.is_some() && reply.block_index.is_some(),
        "live blocks must be matchable"
    );
    c.request(ClientMsg::MarkRead {
        thread: root.clone(),
    })
    .await;
    let t = c.wait_thread(&root, |t| !t.unread).await;
    assert!(!t.unread);

    // A second parent turn, so we can check the fork doesn't see it.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "later question".into(),
    })
    .await;
    c.wait_turn(&root).await;

    // Fork from "the parser is fragile".
    let child = c
        .ack_thread(fork_msg(
            &root,
            &reply,
            "the parser is fragile",
            "Why is it fragile?",
        ))
        .await;
    let ct = c
        .wait_thread(&child, |t| t.state == ThreadState::Running)
        .await;
    let a = ct.anchor.clone().unwrap();
    assert_eq!(a.parent_id, root);
    assert_eq!(a.quote, "the parser is fragile");
    assert_eq!(a.prefix, "Main points: ");
    assert_eq!(a.suffix, " and the tests are thin.");
    assert!(
        a.fork_at_uuid.is_some(),
        "parent idle: cut point fixed immediately"
    );
    assert_eq!(ct.tree_id, root);
    assert_eq!(
        ct.permission_mode.as_deref(),
        Some("auto"),
        "forks inherit the permission mode"
    );
    assert_eq!(ct.question.as_deref(), Some("Why is it fragile?"));
    assert!(!c.wait_turn(&child).await);

    // The child's view starts at the fork: its prompt (quote stripped), then the reply.
    let cm = c.open(&child).await;
    assert!(cm[0].is_fork_prompt);
    assert_eq!(cm[0].markdown, "Why is it fragile?");
    let replies = assistant_text(&cm);
    assert_eq!(replies.len(), 1);
    assert!(
        replies[0].contains("I see 2 user texts: [Review this PR"),
        "{}",
        replies[0]
    );
    assert!(
        !replies[0].contains("later question"),
        "fork saw a later parent turn: {}",
        replies[0]
    );
    // Sibling colours differ from the parent's.
    let ct = c.wait_thread(&child, |t| t.color.is_some()).await;
    let rt = h.daemon.thread(&root).unwrap();
    assert_ne!(ct.color, rt.color);

    // Overlapping selection: refused, pointing at the existing child.
    match c.request(fork_msg(&root, &reply, "parser", "again?")).await {
        ServerEvent::Error {
            code: ErrorCode::Overlap,
            thread,
            ..
        } => assert_eq!(thread.as_deref(), Some(child.as_str())),
        other => panic!("{other:?}"),
    }
    // Adjacent, non-overlapping selection is fine.
    let child2 = c
        .ack_thread(fork_msg(&root, &reply, "tests are thin", "Which tests?"))
        .await;
    c.wait_turn(&child2).await;
    let c2 = h.daemon.thread(&child2).unwrap();
    let c1 = h.daemon.thread(&child).unwrap();
    assert_ne!(c1.color, c2.color, "siblings get different colours");

    // Quote mismatch and unanchorable messages.
    let mut bad = fork_msg(&root, &reply, "Main", "?");
    if let ClientMsg::Fork { quote, .. } = &mut bad {
        *quote = "Nope".into();
    }
    assert!(matches!(
        c.request(bad).await,
        ServerEvent::Error {
            code: ErrorCode::QuoteMismatch,
            ..
        }
    ));

    // Nested fork: from inside the child.
    let creply = cm
        .iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap();
    let grand = c
        .ack_thread(fork_msg(&child, creply, "Fake reply", "deeper"))
        .await;
    assert!(!c.wait_turn(&grand).await);
    let gm = c.open(&grand).await;
    let g = assistant_text(&gm)[0];
    // grandchild sees: root prompt, child's fork prompt, its own fork prompt
    assert!(g.contains("I see 3 user texts"), "{g}");
    assert_eq!(h.daemon.thread(&grand).unwrap().tree_id, root);

    // Active list holds unread finished threads.
    let (threads, active) = c.snapshot().await;
    assert_eq!(threads.len(), 4);
    assert!(active.contains(&child) && active.contains(&grand));
    assert!(!active.contains(&root) || h.daemon.thread(&root).unwrap().unread);
}

#[tokio::test]
async fn deferred_fork_waits_for_parent_turn() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    // The parent's turn pauses on a permission request (default mode).
    let root = new_root(&mut c, &h, "check this [[tool:touch x.txt]]", "default").await;
    let req = c.pending_permission(&root).await;
    assert_eq!(req.tool, "Bash");
    assert_eq!(req.summary, "Bash: touch x.txt");
    assert_eq!(
        h.daemon.thread(&root).unwrap().state,
        ThreadState::NeedsInput
    );

    // Branch from the user's own prompt while the turn is still running.
    let msgs = c.open(&root).await;
    let prompt = msgs
        .iter()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .unwrap()
        .clone();
    let child = c
        .ack_thread(fork_msg(&root, &prompt, "check this", "what is this?"))
        .await;
    let ct = h.daemon.thread(&child).unwrap();
    assert_eq!(ct.state, ThreadState::Running);
    assert!(
        ct.anchor.unwrap().fork_at_uuid.is_none(),
        "cut point waits for the turn to end"
    );

    // Messages sent to the parent while busy are held, not queued mid-turn.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "held message".into(),
    })
    .await;

    c.request(ClientMsg::AnswerPermission {
        thread: root.clone(),
        req_id: req.id,
        allow: true,
        updated_input: None,
        message: None,
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    let ct = c
        .wait_thread(&child, |t| {
            t.anchor.as_ref().unwrap().fork_at_uuid.is_some()
        })
        .await;
    assert!(ct.anchor.is_some());
    assert!(!c.wait_turn(&child).await);
    let cm = c.open(&child).await;
    let reply = assistant_text(&cm)[0];
    // The fork includes the whole first turn (with its tool call), not the held message.
    assert!(reply.contains("I see 2 user texts: [check this"), "{reply}");
    assert!(!reply.contains("held message"), "{reply}");
    // ...which the parent then processes.
    c.wait_turn(&root).await;
    let rm = c.open(&root).await;
    assert!(assistant_text(&rm).last().unwrap().contains("held message"));
    // Tool use and result are in the parent's transcript.
    assert!(rm.iter().any(
        |m| matches!(m.kind, MessageKind::ToolUse { .. }) && m.markdown == "Bash: touch x.txt"
    ));
    assert!(rm.iter().any(|m| matches!(
        m.kind,
        MessageKind::ToolResult {
            is_error: false,
            ..
        }
    )));
}

#[tokio::test]
async fn checkpoint_branches_keep_the_parent() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[reply:Overview one.]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "second [[reply:Overview two.]]".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    let before = c.open(&root).await;
    assert_eq!(assistant_text(&before), ["Overview one.", "Overview two."]);

    // Two checkpoints at the latest turn: same fork point, both allowed.
    let mut kids = Vec::new();
    for q in ["direction one", "direction two"] {
        kids.push(
            c.ack_thread(ClientMsg::Checkpoint {
                parent: root.clone(),
                at: None,
                text: q.into(),
            })
            .await,
        );
    }
    let points: Vec<_> = kids
        .iter()
        .map(|k| {
            let a = h.daemon.thread(k).unwrap().anchor.unwrap();
            assert!(a.checkpoint && a.quote.is_empty());
            a.fork_at_uuid
                .expect("cut point fixed at once (parent idle)")
        })
        .collect();
    assert_eq!(points[0], points[1]);
    for (k, q) in kids.iter().zip(["direction one", "direction two"]) {
        assert!(!c.wait_turn(k).await);
        let m = c.open(k).await;
        let first = m.iter().find(|m| m.role == Role::User).unwrap();
        assert_eq!(first.markdown, q, "no quote to strip");
        assert!(!first.is_fork_prompt);
        let reply = assistant_text(&m)[0];
        assert!(reply.contains("I see 3 user texts: [first"), "{reply}");
        assert!(reply.contains(q), "{reply}");
    }
    // The parent is untouched.
    let after = c.open(&root).await;
    assert_eq!(assistant_text(&after), ["Overview one.", "Overview two."]);

    // A checkpoint at an earlier turn sees only that much history.
    let first_reply = before
        .iter()
        .find(|m| m.markdown == "Overview one.")
        .unwrap()
        .uuid
        .clone();
    let early = c
        .ack_thread(ClientMsg::Checkpoint {
            parent: root.clone(),
            at: Some(first_reply),
            text: "back to one".into(),
        })
        .await;
    assert!(!c.wait_turn(&early).await);
    let m = c.open(&early).await;
    assert!(assistant_text(&m)[0].contains("I see 2 user texts"));

    // Passages in the same message can still be branched (no overlap).
    let two = after
        .iter()
        .find(|m| m.markdown == "Overview two.")
        .unwrap()
        .clone();
    c.ack_thread(fork_msg(&root, &two, "Overview", "why?"))
        .await;

    // While the parent runs, the checkpoint waits for the turn to end.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "third [[slow]]".into(),
    })
    .await;
    c.wait_thread(&root, |t| t.state == ThreadState::Running)
        .await;
    let late = c
        .ack_thread(ClientMsg::Checkpoint {
            parent: root.clone(),
            at: None,
            text: "after three".into(),
        })
        .await;
    assert!(
        h.daemon
            .thread(&late)
            .unwrap()
            .anchor
            .unwrap()
            .fork_at_uuid
            .is_none()
    );
    assert!(!c.wait_turn(&root).await);
    c.wait_thread(&late, |t| t.anchor.as_ref().unwrap().fork_at_uuid.is_some())
        .await;
    assert!(!c.wait_turn(&late).await);
    let m = c.open(&late).await;
    assert!(assistant_text(&m)[0].contains("I see 4 user texts"));
}

#[tokio::test]
async fn permission_deny_and_api_error() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "do [[tool:rm x]]", "default").await;
    let req = c.pending_permission(&root).await;
    c.request(ClientMsg::AnswerPermission {
        thread: root.clone(),
        req_id: req.id.clone(),
        allow: false,
        updated_input: None,
        message: Some("not today".into()),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    let msgs = c.open(&root).await;
    assert!(msgs.iter().any(
        |m| matches!(m.kind, MessageKind::ToolResult { is_error: true, .. })
            && m.markdown == "not today"
    ));
    // Answering twice: not found.
    assert!(matches!(
        c.request(ClientMsg::AnswerPermission {
            thread: root.clone(),
            req_id: req.id,
            allow: true,
            updated_input: None,
            message: None
        })
        .await,
        ServerEvent::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));

    // API error → error state, then recovers on the next turn.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "[[error]]".into(),
    })
    .await;
    assert!(c.wait_turn(&root).await);
    let t = c
        .wait_thread(&root, |t| t.state == ThreadState::Error)
        .await;
    assert!(t.error.unwrap().contains("API Error"));
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "fine now".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    c.wait_thread(&root, |t| t.state == ThreadState::Idle && t.error.is_none())
        .await;

    // Crash → error with stderr.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "[[crash]]".into(),
    })
    .await;
    let t = c
        .wait_thread(&root, |t| t.state == ThreadState::Error)
        .await;
    assert!(t.error.unwrap().contains("simulated crash"));
    // ...and resumes on the next message.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "after crash".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
}

#[tokio::test]
async fn interrupt_is_not_an_error() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "go [[slow]]", "auto").await;
    c.wait_for(|e| matches!(e, ServerEvent::Delta { thread, .. } if *thread == root))
        .await;
    c.request(ClientMsg::Interrupt {
        thread: root.clone(),
    })
    .await;
    assert!(!c.wait_turn(&root).await, "an interrupt is not an error");
    let t = c.wait_thread(&root, |t| t.state == ThreadState::Idle).await;
    assert!(t.error.is_none());
    let msgs = c.open(&root).await;
    assert!(
        msgs.iter().any(
            |m| m.kind == MessageKind::Notice && m.markdown.starts_with("[Request interrupted")
        )
    );
    // The same process takes the next turn.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "continue".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
}

#[tokio::test]
async fn bring_back_reroll_and_settings() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "topic [[reply:Alpha beta gamma.]]", "auto").await;
    c.wait_turn(&root).await;
    let msgs = c.open(&root).await;
    let reply = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap()
        .clone();
    let child = c
        .ack_thread(fork_msg(&root, &reply, "beta", "tell me about beta"))
        .await;
    c.wait_turn(&child).await;
    let sessions_before = std::fs::read_dir(h.claude_dir.join("projects"))
        .unwrap()
        .flatten()
        .map(|d| std::fs::read_dir(d.path()).unwrap().count())
        .sum::<usize>();

    c.request(ClientMsg::BringBack {
        thread: child.clone(),
    })
    .await;
    let chip = match c
        .wait_for(|e| matches!(e, ServerEvent::BringBackReady { .. }))
        .await
    {
        ServerEvent::BringBackReady { parent, chip } => {
            assert_eq!(parent, root);
            chip
        }
        _ => unreachable!(),
    };
    assert_eq!(chip.child_id, child);
    assert_eq!(chip.quote_excerpt, "beta");
    // The summary fork saw the child's history plus the summary prompt.
    assert!(
        chip.summary.contains("I see 3 user texts"),
        "{}",
        chip.summary
    );
    assert!(chip.to_text().starts_with("From \u{201c}beta\u{201d}: "));
    let sessions_after = std::fs::read_dir(h.claude_dir.join("projects"))
        .unwrap()
        .flatten()
        .map(|d| std::fs::read_dir(d.path()).unwrap().count())
        .sum::<usize>();
    assert_eq!(
        sessions_before, sessions_after,
        "bring-back must not persist a session"
    );
    // Bring back on a root is refused.
    assert!(matches!(
        c.request(ClientMsg::BringBack {
            thread: root.clone()
        })
        .await,
        ServerEvent::Error {
            code: ErrorCode::BadRequest,
            ..
        }
    ));

    // Re-roll changes the colour.
    let before = h.daemon.thread(&child).unwrap().color;
    c.request(ClientMsg::RerollColor {
        thread: child.clone(),
    })
    .await;
    let after = c.wait_thread(&child, |t| t.color != before).await.color;
    assert!(after.is_some() && after != before);

    // Settings round-trip and broadcast.
    c.request(ClientMsg::SetSetting {
        key: "sound".into(),
        value: "false".into(),
    })
    .await;
    let ev = c
        .wait_for(|e| matches!(e, ServerEvent::Settings { .. }))
        .await;
    if let ServerEvent::Settings { settings } = ev {
        assert!(settings.contains(&("sound".into(), "false".into())));
    }
}

#[tokio::test]
async fn import_existing_session_and_branch() {
    let h = Harness::new().await;
    // A session made outside Burrow (by "claude" directly).
    let adapter = h.daemon.adapter();
    let sid = uuid::Uuid::new_v4().to_string();
    {
        use burrow_adapter::{AgentAdapter, AgentEvent, RunOpts};
        let mut live = adapter
            .start(
                &h.cwd,
                RunOpts {
                    permission_mode: Some("auto".into()),
                    session_id: Some(sid.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        live.control
            .send_user("outside question [[reply:An outside answer with details.]]")
            .unwrap();
        while let Some(ev) = live.events.recv().await {
            if matches!(ev, AgentEvent::TurnComplete { .. }) {
                break;
            }
        }
        live.control.shutdown();
    }
    let mut c = h.client().await;
    c.send(ClientMsg::ListImportable).await;
    let projects = match c
        .wait_for(|e| matches!(e, ServerEvent::Importable { .. }))
        .await
    {
        ServerEvent::Importable { projects } => projects,
        _ => unreachable!(),
    };
    let s = projects
        .iter()
        .flat_map(|p| &p.sessions)
        .find(|s| s.session_id == sid)
        .expect("listed");
    assert!(s.thread_id.is_none());
    assert_eq!(s.cwd, h.cwd());
    assert!(s.title.starts_with("outside question"));

    let id = c
        .ack_thread(ClientMsg::Import {
            backend: "claude".into(),
            session_id: sid.clone(),
        })
        .await;
    let t = h.daemon.thread(&id).unwrap();
    assert!(t.imported);
    assert_eq!(t.state, ThreadState::Idle);
    // Importing again returns the same thread.
    assert_eq!(
        c.ack_thread(ClientMsg::Import {
            backend: "claude".into(),
            session_id: sid.clone()
        })
        .await,
        id
    );

    let msgs = c.open(&id).await;
    let reply = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap()
        .clone();
    let child = c
        .ack_thread(fork_msg(&id, &reply, "outside answer", "more?"))
        .await;
    assert!(!c.wait_turn(&child).await);
    // Continuing the imported root resumes the original session id.
    c.request(ClientMsg::SendMessage {
        thread: id.clone(),
        text: "continue it".into(),
    })
    .await;
    assert!(!c.wait_turn(&id).await);
    assert_eq!(h.daemon.thread(&id).unwrap().session_id, sid);
}

#[tokio::test]
async fn persistence_across_restart_and_idle_resume() {
    let mut h = Harness::new().await;
    let mut c = h.client().await;
    // Kill idle processes immediately.
    c.request(ClientMsg::SetSetting {
        key: "idle_timeout_secs".into(),
        value: "0".into(),
    })
    .await;
    let root = new_root(&mut c, &h, "first [[reply:One two three.]]", "auto").await;
    c.wait_turn(&root).await;
    let msgs = c.open(&root).await;
    let reply = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap()
        .clone();
    let child = c
        .ack_thread(fork_msg(&root, &reply, "two", "why two?"))
        .await;
    c.wait_turn(&child).await;
    // Reaper stops idle processes.
    for _ in 0..50 {
        if h.daemon.live_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.daemon.live_count(), 0);
    let colors = (
        h.daemon.thread(&root).unwrap().color,
        h.daemon.thread(&child).unwrap().color,
    );

    h.restart().await;
    let mut c = h.client().await;
    let (threads, _) = c.snapshot().await;
    assert_eq!(threads.len(), 2);
    let ct = threads.iter().find(|t| t.id == child).unwrap();
    assert_eq!(ct.anchor.as_ref().unwrap().quote, "two");
    assert_eq!(
        (h.daemon.thread(&root).unwrap().color, ct.color.clone()),
        colors
    );
    assert_eq!(ct.question.as_deref(), Some("why two?"));
    assert!(
        ct.last_answer_line
            .as_deref()
            .unwrap_or("")
            .starts_with("Fake reply"),
        "derived fields rebuilt on start"
    );
    // Highlights survive: the anchor's offsets still match the re-read source.
    let msgs = c.open(&root).await;
    let m = msgs
        .iter()
        .find(|m| m.uuid == ct.anchor.as_ref().unwrap().message_uuid)
        .unwrap();
    let a = ct.anchor.as_ref().unwrap();
    assert_eq!(&m.markdown[a.start..a.end], "two");

    // Resume after restart (process was gone).
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "again".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    let msgs = c.open(&root).await;
    assert!(
        assistant_text(&msgs)
            .last()
            .unwrap()
            .contains("I see 2 user texts")
    );
}

#[tokio::test]
async fn mcp_tree_tools() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "root q [[reply:Root answer here.]]", "auto").await;
    c.wait_turn(&root).await;
    let msgs = c.open(&root).await;
    let reply = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap()
        .clone();
    let child = c
        .ack_thread(fork_msg(&root, &reply, "answer", "branch q"))
        .await;
    c.wait_turn(&child).await;

    // The MCP config handed to claude points at `burrowd mcp`.
    let cfg: serde_json::Value = serde_json::from_slice(
        &std::fs::read(h.data_dir.join("mcp").join(format!("{child}.json"))).unwrap(),
    )
    .unwrap();
    let args: Vec<String> =
        serde_json::from_value(cfg["mcpServers"]["burrow"]["args"].clone()).unwrap();
    assert_eq!(&args[..3], &["mcp", "--thread", child.as_str()]);

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut p = tokio::process::Command::new(env!("CARGO_BIN_EXE_burrowd"))
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = p.stdin.take().unwrap();
    let mut out = BufReader::new(p.stdout.take().unwrap()).lines();
    async fn rpc(
        stdin: &mut tokio::process::ChildStdin,
        out: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        v: serde_json::Value,
    ) -> serde_json::Value {
        stdin.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(10), out.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }
    macro_rules! call {
        ($v:expr) => {
            rpc(&mut stdin, &mut out, $v)
        };
    }
    let init = call!(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}})).await;
    assert_eq!(init["result"]["serverInfo"]["name"], "burrow");
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let tools = call!(serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["burrow_tree", "burrow_read_thread"]);
    let tree = call!(serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"burrow_tree","arguments":{}}})).await;
    let text = tree["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains(&format!("- id={root}")), "{text}");
    assert!(text.contains(&format!("* id={child}")), "{text}");
    assert!(text.contains("quote: \"answer\""), "{text}");
    let read = call!(serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"burrow_read_thread","arguments":{"id": root}}})).await;
    let text = read["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("User: root q") && text.contains("Assistant: Root answer here."),
        "{text}"
    );
    let bad = call!(serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"burrow_read_thread","arguments":{"id":"nope"}}})).await;
    assert_eq!(bad["result"]["isError"], true);
    let unknown = call!(serde_json::json!({"jsonrpc":"2.0","id":6,"method":"nope"})).await;
    assert_eq!(unknown["error"]["code"], -32601);
    drop(stdin);
    let _ = p.wait().await;
}

#[tokio::test]
async fn sessions_continued_outside_burrow_refresh() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    c.request(ClientMsg::SetSetting {
        key: "idle_timeout_secs".into(),
        value: "0".into(),
    })
    .await;
    let root = new_root(&mut c, &h, "hello", "auto").await;
    c.wait_turn(&root).await;
    let before = c.open(&root).await.len();
    while h.daemon.live_count() > 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Continue it with "claude --resume" behind Burrow's back.
    let sid = h.daemon.thread(&root).unwrap().session_id;
    {
        use burrow_adapter::{AgentAdapter, AgentEvent, RunOpts};
        let mut live = h
            .daemon
            .adapter()
            .resume(
                &h.cwd,
                &sid,
                RunOpts {
                    permission_mode: Some("auto".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        live.control.send_user("from the terminal").unwrap();
        while let Some(ev) = live.events.recv().await {
            if matches!(ev, AgentEvent::TurnComplete { .. }) {
                break;
            }
        }
        live.control.shutdown();
    }
    // The watcher picks it up and pushes the new messages.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while c.transcripts.get(&root).map(|m| m.len()).unwrap_or(0) <= before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "watcher did not refresh the transcript"
        );
        c.recv().await;
    }
    let n = c.transcripts[&root].len();
    assert!(n > before);
}

/// What fake-claude's `[[settings]]` reply says about the process that ran
/// the turn (`model=… effort=… ultracode=… add_dirs=… pid=…`).
fn parse_settings(reply: &str) -> std::collections::HashMap<String, String> {
    reply
        .split_whitespace()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The options reported by the `[[settings]]` reply ending `thread`'s view.
async fn reported_settings(
    c: &mut Client,
    thread: &str,
) -> std::collections::HashMap<String, String> {
    let msgs = c.open(thread).await;
    parse_settings(assistant_text(&msgs).last().expect("a reply"))
}

/// Asks `thread`'s process for the options it runs with now.
async fn live_settings(c: &mut Client, thread: &str) -> std::collections::HashMap<String, String> {
    c.request(ClientMsg::SendMessage {
        thread: thread.into(),
        text: "[[settings]]".into(),
    })
    .await;
    assert!(!c.wait_turn(thread).await);
    reported_settings(c, thread).await
}

/// Waits until the daemon has told clients about `thread` with an error
/// containing `needle` (it may have arrived already).
async fn wait_thread_error(c: &mut Client, thread: &str, needle: &str) {
    let told = |c: &Client| {
        c.seen.iter().any(|e| {
            matches!(e, ServerEvent::Error { req: None, thread: Some(t), message, .. }
                if t == thread && message.contains(needle))
        })
    };
    while !told(c) {
        c.recv().await;
    }
}

#[tokio::test]
async fn model_and_effort_change_the_live_process() {
    let h = Harness::new().await;
    // Without --model, claude takes the model in the user's settings.
    std::fs::write(
        h.claude_dir.join("settings.json"),
        r#"{"model": "claude-sonnet-5"}"#,
    )
    .unwrap();
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[settings]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    let first = reported_settings(&mut c, &root).await;
    assert_eq!(
        (first["model"].as_str(), first["effort"].as_str()),
        ("claude-sonnet-5", "none")
    );

    // Effort and ultracode change live and leave the model alone.
    c.request(ClientMsg::SetEffort {
        thread: root.clone(),
        effort: Some("xhigh".into()),
    })
    .await;
    c.request(ClientMsg::SetUltracode {
        thread: root.clone(),
        on: true,
    })
    .await;
    let s = live_settings(&mut c, &root).await;
    assert_eq!(
        (
            s["model"].as_str(),
            s["effort"].as_str(),
            s["ultracode"].as_str()
        ),
        ("claude-sonnet-5", "xhigh", "true")
    );
    assert_eq!(s["pid"], first["pid"], "same process");

    // So does a model, sent right before a message: the message waits for
    // claude's answer.
    c.request(ClientMsg::SetModel {
        thread: root.clone(),
        model: Some("haiku".into()),
    })
    .await;
    assert_eq!(
        h.daemon.thread(&root).unwrap().model.as_deref(),
        Some("haiku")
    );
    assert_eq!(h.daemon.live_count(), 1, "still running");
    let s = live_settings(&mut c, &root).await;
    assert_eq!(
        (s["model"].as_str(), s["effort"].as_str()),
        ("haiku", "xhigh")
    );
    assert_eq!(s["pid"], first["pid"], "same process");

    // Back to the defaults. Claude Code's default model can't be asked for
    // live (it would skip the user's settings): a restart.
    c.request(ClientMsg::SetModel {
        thread: root.clone(),
        model: None,
    })
    .await;
    c.request(ClientMsg::SetEffort {
        thread: root.clone(),
        effort: None,
    })
    .await;
    let s = live_settings(&mut c, &root).await;
    assert_eq!(
        (s["model"].as_str(), s["effort"].as_str()),
        ("claude-sonnet-5", "none")
    );
    assert_ne!(s["pid"], first["pid"], "restarted");
    let pid = s["pid"].clone();

    // Only Claude Code's effort levels (a live claude takes any string).
    match c
        .request(ClientMsg::SetEffort {
            thread: root.clone(),
            effort: Some("extreme".into()),
        })
        .await
    {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected an error, got {other:?}"),
    }

    // Changed mid-turn: the running turn keeps its model; the process gets
    // the new one when the turn ends, before a message held meanwhile.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "long [[slow]]".into(),
    })
    .await;
    c.wait_thread(&root, |t| t.state == ThreadState::Running)
        .await;
    c.request(ClientMsg::SetModel {
        thread: root.clone(),
        model: Some("sonnet".into()),
    })
    .await;
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "[[settings]]".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    assert!(!c.wait_turn(&root).await);
    let s = reported_settings(&mut c, &root).await;
    assert_eq!(
        (s["model"].as_str(), s["pid"].as_str()),
        ("sonnet", pid.as_str())
    );
    let sid = h.daemon.thread(&root).unwrap().session_id;
    let slow_models: Vec<String> = std::fs::read_to_string(session_file(&h, &sid))
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|r| r["type"] == "assistant" && r.to_string().contains(" tick"))
        .map(|r| {
            r["message"]["model"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(slow_models, ["claude-sonnet-5"], "not switched mid-turn");
    assert!(
        !c.seen
            .iter()
            .any(|e| matches!(e, ServerEvent::Error { req: None, .. })),
        "nothing refused"
    );
}

#[tokio::test]
async fn new_sessions_fall_back_to_the_settings() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    for (key, value) in [("default_model", "haiku"), ("default_effort", "low")] {
        c.request(ClientMsg::SetSetting {
            key: key.into(),
            value: value.into(),
        })
        .await;
    }
    let new = |model: Option<&str>, effort: Option<&str>| ClientMsg::NewSession {
        cwd: h.cwd(),
        text: "hi [[settings]]".into(),
        model: model.map(Into::into),
        effort: effort.map(Into::into),
        permission_mode: Some("auto".into()),
        ultracode: false,
        backend: None,
    };
    // Not given: the settings.
    let given_none = c.ack_thread(new(None, None)).await;
    // Empty: Claude Code's own default, whatever the settings say.
    let given_empty = c.ack_thread(new(Some(""), Some(""))).await;
    for t in [&given_none, &given_empty] {
        assert!(!c.wait_turn(t).await);
    }
    let t = h.daemon.thread(&given_none).unwrap();
    assert_eq!(
        (t.model.as_deref(), t.effort.as_deref()),
        (Some("haiku"), Some("low"))
    );
    let t = h.daemon.thread(&given_empty).unwrap();
    assert_eq!((t.model, t.effort), (None, None));
    let s = reported_settings(&mut c, &given_empty).await;
    assert_eq!(
        (s["model"].as_str(), s["effort"].as_str()),
        ("claude-opus-5-5", "none")
    );
}

#[tokio::test]
async fn refused_live_change_restarts_the_process() {
    // A claude without the control requests: fall back to a restart.
    let h = Harness::with_config(|cfg| {
        cfg.claude
            .extra_env
            .push(("FAKE_CLAUDE_REFUSE_CONTROL".into(), "1".into()))
    })
    .await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[settings]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    let first = reported_settings(&mut c, &root).await;

    // A message sent right after the change waits for claude's answer, so
    // it runs on a restarted process with the new model.
    c.request(ClientMsg::SetModel {
        thread: root.clone(),
        model: Some("haiku".into()),
    })
    .await;
    let s = live_settings(&mut c, &root).await;
    assert_eq!(s["model"], "haiku");
    assert_ne!(s["pid"], first["pid"], "a new process");
    let msgs = c.open(&root).await;
    assert_eq!(assistant_text(&msgs).len(), 2, "same session, resumed");
    // The user is told.
    wait_thread_error(&mut c, &root, "could not switch the model").await;

    // Refused when a turn ends: a message held during the turn still gets
    // the new model.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "long [[slow]]".into(),
    })
    .await;
    c.wait_thread(&root, |t| t.state == ThreadState::Running)
        .await;
    c.request(ClientMsg::SetEffort {
        thread: root.clone(),
        effort: Some("high".into()),
    })
    .await;
    for text in ["held [[settings]]", "held too [[settings]]"] {
        c.request(ClientMsg::SendMessage {
            thread: root.clone(),
            text: text.into(),
        })
        .await;
    }
    for _ in 0..3 {
        assert!(!c.wait_turn(&root).await);
    }
    let held = reported_settings(&mut c, &root).await;
    assert_eq!(held["effort"], "high");
    assert_ne!(held["pid"], s["pid"], "restarted before the held message");

    // Ultracode refused: a relaunch wouldn't get it either, so the thread
    // shows it off again and the process keeps running.
    c.request(ClientMsg::SetUltracode {
        thread: root.clone(),
        on: true,
    })
    .await;
    wait_thread_error(&mut c, &root, "could not turn ultracode on").await;
    c.wait_thread(&root, |t| !t.ultracode).await;
    let s = live_settings(&mut c, &root).await;
    assert_eq!(s["ultracode"], "false");
    assert_eq!(s["pid"], held["pid"], "not restarted");
}

#[tokio::test]
async fn ultracode_per_thread() {
    let mut h = Harness::new().await;
    // The thread decides, whatever the user's own settings say.
    std::fs::write(h.claude_dir.join("settings.json"), r#"{"ultracode": true}"#).unwrap();
    let mut c = h.client().await;

    // A new session can start in ultracode (a launch flag).
    let on = c
        .ack_thread(ClientMsg::NewSession {
            cwd: h.cwd(),
            text: "go [[settings]]".into(),
            model: None,
            effort: None,
            permission_mode: Some("auto".into()),
            ultracode: true,
            backend: None,
        })
        .await;
    assert!(!c.wait_turn(&on).await);
    assert!(h.daemon.thread(&on).unwrap().ultracode);
    assert_eq!(reported_settings(&mut c, &on).await["ultracode"], "true");

    // Turned on for an idle thread: its live process gets it, no restart.
    let root = new_root(&mut c, &h, "first [[reply:Alpha beta gamma.]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    let before = live_settings(&mut c, &root).await;
    assert_eq!(
        before["ultracode"], "false",
        "off overrides the user's settings"
    );
    c.request(ClientMsg::SetUltracode {
        thread: root.clone(),
        on: true,
    })
    .await;
    c.wait_thread(&root, |t| t.ultracode).await;
    let after = live_settings(&mut c, &root).await;
    assert_eq!(after["ultracode"], "true");
    assert_eq!(after["pid"], before["pid"], "same process");

    // Branches inherit it.
    let msgs = c.open(&root).await;
    let reply = msgs
        .iter()
        .find(|m| m.markdown == "Alpha beta gamma.")
        .unwrap()
        .clone();
    let child = c
        .ack_thread(fork_msg(&root, &reply, "beta", "why? [[settings]]"))
        .await;
    let checkpoint = c
        .ack_thread(ClientMsg::Checkpoint {
            parent: root.clone(),
            at: None,
            text: "next [[settings]]".into(),
        })
        .await;
    for b in [&child, &checkpoint] {
        assert!(h.daemon.thread(b).unwrap().ultracode);
        assert!(!c.wait_turn(b).await);
        assert_eq!(reported_settings(&mut c, b).await["ultracode"], "true");
    }

    // Turned off mid-turn: applied when the turn ends, before the held message.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "long [[slow]]".into(),
    })
    .await;
    c.wait_thread(&root, |t| t.state == ThreadState::Running)
        .await;
    c.request(ClientMsg::SetUltracode {
        thread: root.clone(),
        on: false,
    })
    .await;
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "[[settings]]".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    assert!(!c.wait_turn(&root).await);
    let s = reported_settings(&mut c, &root).await;
    assert_eq!(s["ultracode"], "false");
    assert_eq!(s["pid"], before["pid"]);

    // Stored per thread: survives a daemon restart.
    h.restart().await;
    assert!(!h.daemon.thread(&root).unwrap().ultracode);
    for t in [&on, &child, &checkpoint] {
        assert!(h.daemon.thread(t).unwrap().ultracode);
    }
    let mut c = h.client().await;
    let s = live_settings(&mut c, &child).await;
    assert_eq!(s["ultracode"], "true", "resumed with --settings");
}

#[tokio::test]
async fn uploads_are_stored_for_sessions() {
    use base64::Engine;
    use burrow_protocol::MAX_UPLOAD_BYTES;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let h = Harness::new().await;
    let mut c = h.client().await;
    let mut other = h.client().await;
    let uploads = std::fs::canonicalize(h.data_dir.join("uploads")).unwrap();

    let (name, path) = match c
        .request(ClientMsg::Upload {
            name: "../../etc/notes.txt".into(),
            data: b64(b"hello upload"),
        })
        .await
    {
        ServerEvent::Uploaded { name, path, .. } => (name, PathBuf::from(path)),
        other => panic!("expected Uploaded, got {other:?}"),
    };
    assert_eq!(name, "notes.txt", "a safe basename");
    assert_eq!(path.parent().unwrap().parent().unwrap(), uploads);
    assert_eq!(std::fs::read(&path).unwrap(), b"hello upload");
    // No hidden files; equal names don't collide.
    match c
        .request(ClientMsg::Upload {
            name: ".notes.txt".into(),
            data: b64(b"second"),
        })
        .await
    {
        ServerEvent::Uploaded { name, path: p2, .. } => {
            assert_eq!(name, "notes.txt");
            assert_ne!(PathBuf::from(&p2), path);
            assert_eq!(std::fs::read(&p2).unwrap(), b"second");
        }
        other => panic!("expected Uploaded, got {other:?}"),
    }

    // Bad payloads are refused. The oversized one is far bigger than a
    // default WebSocket frame: it must still reach the daemon.
    for data in [
        "not base64!".to_string(),
        b64(&vec![0u8; MAX_UPLOAD_BYTES + 1]),
    ] {
        match c
            .request(ClientMsg::Upload {
                name: "x.bin".into(),
                data,
            })
            .await
        {
            ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    // Only the uploader hears about it.
    other
        .request(ClientMsg::CloseThread { thread: "-".into() })
        .await;
    assert!(
        !other
            .seen
            .iter()
            .any(|e| matches!(e, ServerEvent::Uploaded { .. }))
    );

    // Sessions may read uploads without asking.
    let root = new_root(&mut c, &h, "look [[settings]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    assert_eq!(
        reported_settings(&mut c, &root).await["add_dirs"],
        uploads.display().to_string()
    );
}

/// Runs one turn of `claude` outside Burrow: a new session `sid` (or a
/// resumed one with `resume`) in the harness cwd.
async fn outside_turn(h: &Harness, sid: &str, resume: bool, text: &str) {
    use burrow_adapter::{AgentAdapter, AgentEvent, RunOpts};
    let adapter = h.daemon.adapter();
    let opts = RunOpts {
        permission_mode: Some("auto".into()),
        session_id: (!resume).then(|| sid.to_string()),
        ..Default::default()
    };
    let mut live = if resume {
        adapter.resume(&h.cwd, sid, opts).await.unwrap()
    } else {
        adapter.start(&h.cwd, opts).await.unwrap()
    };
    live.control.send_user(text).unwrap();
    while let Some(ev) = live.events.recv().await {
        if matches!(ev, AgentEvent::TurnComplete { .. }) {
            break;
        }
    }
    live.control.shutdown();
}

fn session_file(h: &Harness, sid: &str) -> PathBuf {
    std::fs::read_dir(h.claude_dir.join("projects"))
        .unwrap()
        .flatten()
        .map(|d| d.path().join(format!("{sid}.jsonl")))
        .find(|p| p.is_file())
        .expect("session file")
}

/// Waits for a ThreadUpdated about session `sid` that satisfies `pred`.
async fn wait_session(c: &mut Client, sid: &str, pred: impl Fn(&Thread) -> bool) -> Thread {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no matching update for session {sid}"
        );
        let ev = tokio::time::timeout(Duration::from_secs(10), c.recv())
            .await
            .expect("timed out");
        if let ServerEvent::ThreadUpdated { thread } = ev
            && thread.session_id == sid
            && pred(&thread)
        {
            return thread;
        }
    }
}

#[tokio::test]
async fn mirrors_claude_code_sessions() {
    let mut h = Harness::with_config(|c| c.mirror_sessions = true).await;
    let mut c = h.client().await;

    // A session started in Claude Code shows up as a tree, read and idle.
    let a = uuid::Uuid::new_v4().to_string();
    outside_turn(&h, &a, false, "first outside [[reply:Answer A.]]").await;
    let t = wait_session(&mut c, &a, |_| true).await;
    assert!(t.imported && t.parent_id.is_none());
    assert!(!t.unread && t.state == ThreadState::Idle);
    assert!(t.title.as_deref().unwrap().starts_with("first outside"));
    let id = t.id.clone();
    let first_seen = t.updated_at;

    // Continuing it there moves it up (recency) without marking it unread.
    tokio::time::sleep(Duration::from_millis(20)).await;
    outside_turn(&h, &a, true, "second outside [[reply:Answer B.]]").await;
    let t = wait_session(&mut c, &a, |t| t.updated_at > first_seen).await;
    assert_eq!(t.id, id, "same thread, not a new one");
    assert!(!t.unread);

    // A rename in Claude Code is followed...
    let file = session_file(&h, &a);
    let rename = |title: &str| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"custom-title","customTitle":"{title}","sessionId":"{a}"}}"#
        )
        .unwrap();
    };
    rename("Renamed in Claude Code");
    wait_session(&mut c, &a, |t| {
        t.title.as_deref() == Some("Renamed in Claude Code")
    })
    .await;
    // ...and one made in Burrow survives later activity there.
    c.request(ClientMsg::SetTitle {
        thread: id.clone(),
        title: "Renamed in Burrow".into(),
    })
    .await;
    outside_turn(&h, &a, true, "third outside").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        h.daemon.thread(&id).unwrap().title.as_deref(),
        Some("Renamed in Burrow")
    );

    // Sessions Burrow starts are not mirrored a second time.
    let root = new_root(&mut c, &h, "native", "auto").await;
    c.wait_turn(&root).await;
    let native_sid = h.daemon.thread(&root).unwrap().session_id;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let count = |h: &Harness, sid: &str| {
        h.daemon
            .snapshot_threads()
            .into_iter()
            .filter(|t| t.session_id == sid)
            .count()
    };
    assert_eq!(count(&h, &native_sid), 1);

    // Sessions made while burrowd was down are imported at startup.
    let b = uuid::Uuid::new_v4().to_string();
    outside_turn(&h, &b, false, "made while burrowd was down").await;
    h.restart_with(|c| c.mirror_sessions = true).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while count(&h, &b) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "not imported at startup"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(count(&h, &a), 1, "no duplicate after a restart");
    assert_eq!(count(&h, &native_sid), 1);

    // Mirroring can be switched off.
    let mut c = h.client().await;
    c.request(ClientMsg::SetSetting {
        key: "mirror_sessions".into(),
        value: "false".into(),
    })
    .await;
    let d = uuid::Uuid::new_v4().to_string();
    outside_turn(&h, &d, false, "not mirrored").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(count(&h, &d), 0);
}

/// `BURROW_REAL_CLAUDE=mock`: the daemon drives the real `claude` binary
/// against tools/mock-anthropic (no login, no network). Checks forks, a
/// deferred fork, and that claude loads `burrowd mcp` via --mcp-config.
#[tokio::test]
async fn real_claude_via_mock_api() {
    if std::env::var("BURROW_REAL_CLAUDE").ok().as_deref() != Some("mock") {
        eprintln!("skipped: set BURROW_REAL_CLAUDE=mock");
        return;
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let logdir = tempfile::tempdir().unwrap();
    let log = logdir.path().join("mock.log");
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/mock-anthropic/server.mjs");
    let mut mock = std::process::Command::new("node")
        .arg(server)
        .arg(port.to_string())
        .env("MOCK_LOG", &log)
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    let home = logdir.path().join("home");
    std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
    let h = Harness::with_config(|cfg| {
        cfg.claude.bin = std::env::var_os("BURROW_CLAUDE_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| "claude".into());
        cfg.claude.config_dir = Some(home.join(".claude"));
        cfg.claude.env_clear = true;
        cfg.claude.extra_env = vec![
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
        ];
    })
    .await;
    let mut c = h.client().await;

    let root = new_root(&mut c, &h, "first question", "auto").await;
    assert!(!c.wait_turn(&root).await);
    let msgs = c.open(&root).await;
    let reply = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap()
        .clone();
    assert!(
        reply.markdown.contains("I see 1 user texts"),
        "{}",
        reply.markdown
    );
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "second question".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);

    let child = c
        .ack_thread(fork_msg(&root, &reply, "Mock reply", "what about this?"))
        .await;
    assert!(!c.wait_turn(&child).await);
    let cm = c.open(&child).await;
    assert!(
        cm[0].is_fork_prompt && cm[0].markdown == "what about this?",
        "{cm:?}"
    );
    let r = assistant_text(&cm)[0];
    assert!(
        r.contains("I see 2 user texts: [first question | > Mock reply"),
        "{r}"
    );
    assert!(!r.contains("second question"), "{r}");

    // Tool call in auto mode: runs without a prompt.
    c.request(ClientMsg::SendMessage {
        thread: root.clone(),
        text: "now TOOL:touch made.txt".into(),
    })
    .await;
    let t = h.daemon.thread(&root).unwrap();
    assert_eq!(t.permission_mode.as_deref(), Some("auto"));
    c.wait_turn(&root).await; // auto mode: no prompt, tool runs
    assert!(h.cwd.join("made.txt").exists());

    // claude loaded our MCP server: its tools reached the model.
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        logged.contains("mcp__burrow__burrow_tree"),
        "burrow MCP tools were not offered to the model"
    );
    let _ = mock.kill();
    let _ = mock.wait();
}
