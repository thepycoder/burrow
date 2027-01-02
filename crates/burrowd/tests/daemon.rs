//! Daemon integration tests over the WebSocket protocol, with fake-claude.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;

use burrow_protocol::{
    self as proto, ClientEnvelope, ClientMsg, ErrorCode, Message, MessageKind, Role, ServerEvent,
    ServerMsg, Thread, ThreadState, TitleSource,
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
        self.client_with("").await
    }

    /// A client whose `/ws` URL has `extra` added (`&profile=work`).
    async fn client_with(&self, extra: &str) -> Client {
        let url = format!("ws://{}/ws?token={}{extra}", self.addr, self.token);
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

    /// Sends and waits for the matching Ack/Uploaded/Image/Error (other
    /// events are kept).
    async fn request(&mut self, msg: ClientMsg) -> ServerEvent {
        let req = self.send(msg).await;
        let mut skipped = VecDeque::new();
        let found = loop {
            let ev = self.recv().await;
            match &ev {
                ServerEvent::Ack { req: Some(r), .. }
                | ServerEvent::Uploaded { req: Some(r), .. }
                | ServerEvent::Image { req: Some(r), .. }
                | ServerEvent::LinkedImage { req: Some(r), .. }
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

    /// Sends a request answered by a Snapshot (`ListTrees`) and returns it.
    async fn request_reply(&mut self, msg: ClientMsg) -> ServerEvent {
        self.send(msg).await;
        self.wait_for(|ev| matches!(ev, ServerEvent::Snapshot { .. }))
            .await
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
            ServerEvent::ThreadsRemoved { threads } => {
                for id in threads {
                    self.threads.remove(id);
                }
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
            ServerEvent::TranscriptTail {
                thread,
                from,
                messages,
            } => {
                let t = self
                    .transcripts
                    .get_mut(thread)
                    .expect("tail of an open transcript");
                assert!(t.len() >= *from as usize, "tail past the end");
                t.truncate(*from as usize);
                t.extend(messages.iter().cloned());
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

    /// Every event that arrives within `window`.
    async fn events_during(&mut self, window: Duration) -> Vec<ServerEvent> {
        let mut got: Vec<ServerEvent> = self.pending.drain(..).collect();
        let end = tokio::time::Instant::now() + window;
        while let Ok(ev) = tokio::time::timeout_at(end, self.recv()).await {
            got.push(ev);
        }
        got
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
        attachments: Vec::new(),
        parent: parent.into(),
        message_uuid: m.uuid.clone(),
        start,
        end: start + needle.len(),
        quote: needle.into(),
        prefix: String::new(),
        suffix: String::new(),
        text: question.into(),
        backend: None,
        model: None,
        effort: None,
        permission_mode: None,
        ultracode: false,
    }
}

async fn new_root(c: &mut Client, h: &Harness, text: &str, mode: &str) -> String {
    c.ack_thread(ClientMsg::NewSession {
        topic: None,
        attachments: Vec::new(),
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

/// Topics: made, filled, renamed and removed, for every client, and still
/// there after a restart. Filing isn't activity.
#[tokio::test]
async fn topics_group_trees() {
    let mut h = Harness::new().await;
    let mut c = h.client().await;
    let id = new_root(&mut c, &h, "Build a [[long]] voice bot", "default").await;
    c.wait_turn(&id).await;
    let before = h.daemon.thread(&id).unwrap().updated_at;
    let topics = |h: &Harness| match h.daemon.snapshot() {
        ServerEvent::Snapshot { topics, .. } => topics,
        _ => unreachable!(),
    };
    let ok = |ev: ServerEvent| assert!(matches!(ev, ServerEvent::Ack { .. }), "{ev:?}");
    let refused = |ev: ServerEvent| assert!(matches!(ev, ServerEvent::Error { .. }), "{ev:?}");

    ok(c.request(ClientMsg::CreateTopic {
        name: "  Voice   bot ".into(),
        threads: vec![id.clone()],
    })
    .await);
    // The same name again is the same topic.
    ok(c.request(ClientMsg::CreateTopic {
        name: "voice bot".into(),
        threads: vec![],
    })
    .await);
    let all = topics(&h);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].name, "Voice bot");
    let voice = all[0].id.clone();
    let t = h.daemon.thread(&id).unwrap();
    assert_eq!((t.topic.as_ref(), t.topic_set), (Some(&voice), true));
    assert_eq!(t.updated_at, before);

    // A session can start in a topic; one that is gone leaves it loose.
    let start = |topic: &str, h: &Harness| ClientMsg::NewSession {
        topic: Some(topic.into()),
        attachments: Vec::new(),
        cwd: h.cwd(),
        text: "Pick a microphone".into(),
        model: None,
        effort: None,
        permission_mode: None,
        ultracode: false,
        backend: None,
    };
    let second = c.ack_thread(start(&voice, &h)).await;
    assert_eq!(h.daemon.thread(&second).unwrap().topic, Some(voice.clone()));
    let third = c.ack_thread(start("gone", &h)).await;
    let t = h.daemon.thread(&third).unwrap();
    assert_eq!((t.topic, t.topic_set), (None, false));
    for id in [&second, &third] {
        c.wait_turn(id).await;
    }

    ok(c.request(ClientMsg::CreateTopic {
        name: "Finances".into(),
        threads: vec![],
    })
    .await);
    refused(
        c.request(ClientMsg::RenameTopic {
            topic: voice.clone(),
            name: "FINANCES".into(),
        })
        .await,
    );
    refused(
        c.request(ClientMsg::CreateTopic {
            name: "  ".into(),
            threads: vec![],
        })
        .await,
    );
    refused(
        c.request(ClientMsg::SetTopic {
            thread: id.clone(),
            topic: Some("gone".into()),
        })
        .await,
    );
    ok(c.request(ClientMsg::RenameTopic {
        topic: voice.clone(),
        name: "Voice assistant".into(),
    })
    .await);
    ok(c.request(ClientMsg::SetTopic {
        thread: second.clone(),
        topic: None,
    })
    .await);

    h.restart().await;
    let mut c = h.client().await;
    let names: Vec<String> = topics(&h).into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["Voice assistant", "Finances"]);
    assert_eq!(h.daemon.thread(&id).unwrap().topic, Some(voice.clone()));
    let t = h.daemon.thread(&second).unwrap();
    assert_eq!((t.topic, t.topic_set), (None, true), "loose by choice");

    ok(c.request(ClientMsg::DeleteTopic { topic: voice }).await);
    let t = h.daemon.thread(&id).unwrap();
    assert_eq!((t.topic, t.topic_set), (None, true), "not to be refiled");
    h.restart().await;
    assert_eq!(topics(&h).len(), 1);
}

/// Sessions are filed after their first turn: into a topic that fits, into
/// a new one once there are two, and never against the user.
#[tokio::test]
async fn sessions_are_filed_into_topics() {
    let mut h = Harness::new().await;
    let mut c = h.client().await;
    let topics = |h: &Harness| match h.daemon.snapshot() {
        ServerEvent::Snapshot { topics, .. } => topics,
        _ => unreachable!(),
    };
    let named = |t: &Thread| t.title_source == TitleSource::Generated;

    // One alone makes no topic.
    let first = new_root(&mut c, &h, "About beans when to sow?", "auto").await;
    c.wait_thread(&first, named).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(topics(&h), []);
    // A second does, and brings the first along. Filing isn't activity.
    let before = h.daemon.thread(&first).unwrap().updated_at;
    let second = new_root(&mut c, &h, "About beans which soil?", "auto").await;
    c.wait_thread(&second, |t| t.topic.is_some()).await;
    let t = c.wait_thread(&first, |t| t.topic.is_some()).await;
    assert_eq!((t.topic_set, t.updated_at), (false, before));
    let all = topics(&h);
    assert_eq!((all.len(), all[0].name.as_str()), (1, "beans"));
    assert_eq!(all[0].named_by.as_deref(), Some("claude"));
    // The next joins the topic that is there.
    let third = new_root(&mut c, &h, "About beans and water?", "auto").await;
    let t = c.wait_thread(&third, |t| t.topic.is_some()).await;
    assert_eq!(t.topic.as_ref(), Some(&all[0].id));

    // The user takes one out: another turn leaves it there.
    c.request(ClientMsg::SetTopic {
        thread: third.clone(),
        topic: None,
    })
    .await;
    h.restart().await;
    let mut c = h.client().await;
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: third.clone(),
        text: "More".into(),
    })
    .await;
    c.wait_turn(&third).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = h.daemon.thread(&third).unwrap();
    assert_eq!((t.topic, t.topic_set), (None, true));
    assert_eq!(topics(&h).len(), 1);
}

/// Reading, renaming or marking a session isn't activity, so it and its
/// topic keep their place. Stamps older versions left are put right.
#[tokio::test]
async fn only_messages_make_a_session_recent() {
    let mut h = Harness::new().await;
    let mut c = h.client().await;
    let id = new_root(&mut c, &h, "Soil", "default").await;
    c.wait_thread(&id, |t| t.title_source == TitleSource::Generated)
        .await;
    let at = |h: &Harness| h.daemon.thread(&id).unwrap().updated_at;
    let before = at(&h);
    tokio::time::sleep(Duration::from_millis(5)).await;
    for msg in [
        ClientMsg::MarkRead { thread: id.clone() },
        ClientMsg::Visit { thread: id.clone() },
        ClientMsg::SetTitle {
            thread: id.clone(),
            title: "Mine".into(),
        },
        ClientMsg::SetTodo {
            thread: id.clone(),
            todo: true,
        },
        ClientMsg::RerollColor { thread: id.clone() },
        ClientMsg::SetModel {
            thread: id.clone(),
            model: Some("opus".into()),
        },
    ] {
        let ev = c.request(msg).await;
        assert!(matches!(ev, ServerEvent::Ack { .. }), "{ev:?}");
    }
    assert_eq!(at(&h), before);
    // Opening it counts for the Recent list only, and survives a restart.
    let visited = h.daemon.thread(&id).unwrap().visited_at;
    assert!(visited > before, "{visited} {before}");

    let day = 24 * 60 * 60 * 1000;
    rusqlite::Connection::open(h.data_dir.join("burrow.db"))
        .unwrap()
        .execute("UPDATE thread SET updated_at = ?1", [before + day])
        .unwrap();
    h.restart().await;
    assert!(at(&h) <= before, "back to its last message");
    assert_eq!(h.daemon.thread(&id).unwrap().visited_at, visited);
    assert!(at(&h) > before - day);
    c = h.client().await;
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: id.clone(),
        text: "More".into(),
    })
    .await;
    c.wait_turn(&id).await;
    assert!(at(&h) > before);
    assert!(h.daemon.thread(&id).unwrap().visited_at > visited);
}

/// Statuses are written while a client shows them, and only for topics
/// where something was said since.
#[tokio::test]
async fn topics_get_a_status_while_watched() {
    let mut h = Harness::with_config(|_| {}).await;
    let mut c = h.client().await;
    let statuses = |h: &Harness| match h.daemon.snapshot() {
        ServerEvent::Snapshot { statuses, .. } => statuses,
        _ => unreachable!(),
    };
    async fn until(what: &str, f: impl Fn() -> bool) {
        for _ in 0..100 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what}");
    }
    let pause = || tokio::time::sleep(Duration::from_millis(400));

    let id = new_root(&mut c, &h, "Soil [[reply:Use compost.]]", "default").await;
    c.wait_turn(&id).await;
    c.request(ClientMsg::CreateTopic {
        name: "Garden".into(),
        threads: vec![id.clone()],
    })
    .await;
    c.request(ClientMsg::CreateTopic {
        name: "Empty".into(),
        threads: vec![],
    })
    .await;
    pause().await;
    assert_eq!(statuses(&h), [], "nobody looks");

    c.request(ClientMsg::WatchStatuses { on: true }).await;
    until("a status", || !statuses(&h).is_empty()).await;
    let all = statuses(&h);
    assert_eq!(all.len(), 1);
    let first = all[0].clone();
    let lines: Vec<_> = first
        .lines
        .iter()
        .map(|l| (l.text.as_str(), &l.thread))
        .collect();
    assert_eq!(lines, [("Use compost.", &id), ("1 shown", &id)]);
    assert_eq!((first.by.as_str(), first.left_out), ("claude", 0));

    // Reading a session says nothing new; looking again writes nothing.
    c.request(ClientMsg::MarkRead { thread: id.clone() }).await;
    for on in [false, true] {
        c.request(ClientMsg::WatchStatuses { on }).await;
    }
    pause().await;
    assert_eq!(statuses(&h), [first.clone()]);
    // A turn that ends does, while someone looks.
    let more = |text: &str| ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: id.clone(),
        text: text.into(),
    };
    c.request(more("Then [[reply:Add sand.]]")).await;
    c.wait_turn(&id).await;
    until("a new status", || {
        statuses(&h)[0].lines[0].text == "Add sand."
    })
    .await;
    // A client that left doesn't look any more.
    drop(c);
    pause().await;
    let mut c = h.client().await;
    c.request(more("And [[reply:Add water.]]")).await;
    c.wait_turn(&id).await;
    pause().await;
    assert_eq!(statuses(&h)[0].lines[0].text, "Add sand.");

    // Kept, and gone with its topic.
    h.restart().await;
    let mut c = h.client().await;
    let kept = statuses(&h);
    assert_eq!(kept[0].lines[0].text, "Add sand.");
    c.request(ClientMsg::DeleteTopic {
        topic: kept[0].topic.clone(),
    })
    .await;
    assert_eq!(statuses(&h), []);
    h.restart().await;
    assert_eq!(statuses(&h), []);
}

/// Gists are written while a client shows them, by the thread's own agent,
/// and kept.
#[tokio::test]
async fn threads_get_a_gist_while_watched() {
    let mut h = Harness::with_config(|_| {}).await;
    let mut c = h.client().await;
    let id = new_root(&mut c, &h, "Soil [[reply:Use compost.]]", "default").await;
    c.wait_turn(&id).await;
    // Turning them on answers with all there are: none yet.
    c.request(ClientMsg::WatchGists { on: true }).await;
    let first = c
        .wait_for(|ev| matches!(ev, ServerEvent::Gists { .. }))
        .await;
    assert_eq!(first, ServerEvent::Gists { gists: vec![] });
    let ServerEvent::Gists { gists } = c
        .wait_for(|ev| matches!(ev, ServerEvent::Gists { gists } if !gists.is_empty()))
        .await
    else {
        unreachable!()
    };
    assert_eq!(gists.len(), 1);
    assert_eq!(gists[0].thread, id);
    // The model's label is dropped.
    assert_eq!(gists[0].text, "fake keywords, test \u{b7} done: answered");

    h.restart().await;
    let mut c = h.client().await;
    c.request(ClientMsg::WatchGists { on: true }).await;
    let ServerEvent::Gists { gists: kept } = c
        .wait_for(|ev| matches!(ev, ServerEvent::Gists { .. }))
        .await
    else {
        unreachable!()
    };
    assert_eq!(kept, gists);
}

/// An agent that can't write one leaves the old; looking again tries again.
#[tokio::test]
async fn a_failed_status_is_tried_again() {
    let h = Harness::with_config(|cfg| {
        cfg.claude
            .extra_env
            .push(("FAKE_CLAUDE_TITLE_FAIL".into(), "1".into()))
    })
    .await;
    let mut c = h.client().await;
    let id = new_root(&mut c, &h, "Soil", "default").await;
    c.wait_turn(&id).await;
    c.request(ClientMsg::CreateTopic {
        name: "Garden".into(),
        threads: vec![id],
    })
    .await;
    c.request(ClientMsg::WatchStatuses { on: true }).await;
    let mut writing = Vec::new();
    while writing.len() < 2 {
        if let ServerEvent::TopicStatuses {
            statuses,
            writing: w,
        } = c.recv().await
        {
            assert_eq!(statuses, []);
            writing.push(w.len());
        }
    }
    assert_eq!(writing, [1, 0], "not left as being written");
    c.request(ClientMsg::WatchStatuses { on: true }).await;
    loop {
        if let ServerEvent::TopicStatuses { writing, .. } = c.recv().await {
            assert_eq!(writing.len(), 1);
            break;
        }
    }
}

/// The sessions there already are filed once, at the first start that can.
#[tokio::test]
async fn earlier_sessions_are_filed_once() {
    let mut h = Harness::with_config(|cfg| {
        cfg.claude
            .extra_env
            .push(("FAKE_CLAUDE_TITLE_FAIL".into(), "1".into()))
    })
    .await;
    let mut c = h.client().await;
    let mut ids = Vec::new();
    for text in ["About beans now", "About beans later", "Else"] {
        let id = new_root(&mut c, &h, text, "auto").await;
        c.wait_turn(&id).await;
        ids.push(id);
    }
    let db = h.data_dir.join("burrow.db");
    let sql = |q: &str| {
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(q, [])
            .unwrap()
    };
    // As if they were there before filing was.
    sql("DELETE FROM meta WHERE key = 'first_filing'");
    h.restart().await;
    let filed = |h: &Harness| -> Vec<bool> {
        ids.iter()
            .map(|id| h.daemon.thread(id).unwrap().topic.is_some())
            .collect()
    };
    for _ in 0..100 {
        if filed(&h)[0] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(filed(&h), [true, true, false]);
    // Not at the next start.
    tokio::time::sleep(Duration::from_millis(200)).await;
    sql("UPDATE thread SET topic_id = NULL");
    h.restart().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(filed(&h), [false, false, false]);
}

/// Sessions name their agent: an unknown one is refused, and Copilot and
/// Codex only run when the daemon has that backend (test daemons don't).
/// The snapshot then offers neither.
#[tokio::test]
async fn agents_models_are_asked_for_and_kept() {
    let listed = |h: &Harness| {
        let ServerEvent::Snapshot { agent_models, .. } = h.daemon.snapshot() else {
            panic!()
        };
        agent_models
            .into_iter()
            .find(|l| l.backend == "claude")
            .map(|l| l.models)
    };
    let mut h = Harness::with_config(|c| c.probe_models = true).await;
    let mut models = None;
    for _ in 0..100 {
        models = listed(&h);
        if models.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let models = models.expect("Claude Code's models are listed");
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["claude-opus-5-6", "claude-opus-5-5"]
    );
    assert!(models[0].default);
    assert_eq!(models[0].efforts, ["low", "medium", "high"]);
    // Kept across a restart that doesn't ask again.
    h.restart().await;
    assert_eq!(listed(&h), Some(models));
}

#[tokio::test]
async fn backends_are_checked() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let new = |backend: &str| ClientMsg::NewSession {
        topic: None,
        attachments: Vec::new(),
        cwd: h.cwd(),
        text: "hi".into(),
        model: None,
        effort: None,
        permission_mode: None,
        ultracode: false,
        backend: Some(backend.into()),
    };
    match c.request(new("gemini")).await {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected an error, got {other:?}"),
    }
    for (backend, name) in [("copilot", "Copilot"), ("codex", "Codex")] {
        match c.request(new(backend)).await {
            ServerEvent::Error { code, message, .. } => {
                assert_eq!(code, ErrorCode::Backend);
                assert!(message.contains(name), "{message}");
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }
    let id = c.ack_thread(new("claude")).await;
    let t = h.daemon.thread(&id).unwrap();
    assert_eq!(t.backend, "claude");
    assert!(!t.session_id.is_empty(), "Claude's id is assigned up front");
    let ServerEvent::Snapshot { features, .. } = h.daemon.snapshot() else {
        panic!()
    };
    assert!(!features.iter().any(|f| f == "copilot" || f == "codex"));
}

#[tokio::test]
async fn token_is_required() {
    let h = Harness::new().await;
    let url = format!("ws://{}/ws?token=wrong", h.addr);
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
    let url = format!("ws://{}/ws", h.addr);
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
}

/// Kills a child process (by its PID) when dropped.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `burrowd serve` stopped with SIGTERM (or Ctrl-C) closes each WebSocket
/// with a Close frame (1001, going away) and exits cleanly, so clients can
/// tell a restart from a network failure.
#[tokio::test]
async fn sigterm_closes_connections_cleanly() {
    use std::io::BufRead;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("claude/projects")).unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_burrowd"))
        .args(["serve", "--listen", "127.0.0.1:0", "--no-mcp"])
        .env("BURROW_DATA_DIR", tmp.path().join("data"))
        .env(
            "BURROW_CLAUDE_BIN",
            burrow_adapter::testing::fake_claude_bin(),
        )
        .env("CLAUDE_CONFIG_DIR", tmp.path().join("claude"))
        .env("RUST_LOG", "burrowd=info")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    let child = KillOnDrop(child);
    // The first run prints the URL with its token.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            if let Some(i) = line.find("http://") {
                let _ = tx.send(line[i + "http://".len()..].trim().to_string());
            }
        }
    });
    let url = loop {
        let line = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        if line.contains("token=") {
            break line;
        }
    };
    let (host, token) = url.split_once("/?token=").unwrap();
    let ws_url = format!("ws://{host}/ws?token={token}");
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.unwrap();
    // The Snapshot: the connection runs.
    assert!(matches!(ws.next().await, Some(Ok(Ws::Text(_)))));
    let pid = child.0.id().to_string();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(killed.success());
    let close = loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
            Ok(Some(Ok(Ws::Close(frame)))) => break frame,
            Ok(Some(Ok(_))) => continue,
            other => panic!("no Close frame: {other:?}"),
        }
    };
    let code = close.map(|f| u16::from(f.code));
    assert_eq!(code, Some(1001));
    let mut child = child;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = child.0.try_wait().unwrap() {
            break s;
        }
        assert!(std::time::Instant::now() < deadline, "still running");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(status.success(), "{status:?}");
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
        refine: false,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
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
                attachments: Vec::new(),
                parent: root.clone(),
                at: None,
                text: q.into(),
                backend: None,
                model: None,
                effort: None,
                permission_mode: None,
                ultracode: false,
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
        // The checkpoint's scope rule went first (the fake shows the start).
        assert!(
            reply.contains("<burrow> You are a branch in Burrow"),
            "{reply}"
        );
        assert!(
            first
                .note
                .as_deref()
                .is_some_and(|n| n.contains("one direction"))
        );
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
            attachments: Vec::new(),
            parent: root.clone(),
            at: Some(first_reply),
            text: "back to one".into(),
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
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
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "third [[slow]]".into(),
    })
    .await;
    c.wait_thread(&root, |t| t.state == ThreadState::Running)
        .await;
    // Asked mid-turn, once claude has recorded the prompt (for before that,
    // see a_checkpoint_right_after_a_message_follows_its_turn).
    while !c.transcripts[&root]
        .iter()
        .any(|m| m.role == Role::User && m.markdown == "third [[slow]]")
    {
        c.recv().await;
    }
    let late = c
        .ack_thread(ClientMsg::Checkpoint {
            attachments: Vec::new(),
            parent: root.clone(),
            at: None,
            text: "after three".into(),
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    let waiting = h.daemon.thread(&late).unwrap().anchor.unwrap();
    assert!(waiting.fork_at_uuid.is_none(), "{waiting:?}");
    assert!(!c.wait_turn(&root).await);
    c.wait_thread(&late, |t| t.anchor.as_ref().unwrap().fork_at_uuid.is_some())
        .await;
    assert!(!c.wait_turn(&late).await);
    let m = c.open(&late).await;
    assert!(assistant_text(&m)[0].contains("I see 4 user texts"));
    // Anchored in the turn's reply, which ended while it waited.
    let parent = c.open(&root).await;
    let third_reply = parent
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text);
    assert_eq!(
        h.daemon.thread(&late).unwrap().anchor.unwrap().message_uuid,
        third_reply.unwrap().uuid
    );
}

/// A checkpoint branch made its parent's main line (SPEC §6.2d): the parent
/// keeps it, across a restart, and can have its line back. A passage
/// branch can't be made main.
#[tokio::test]
async fn a_checkpoint_branch_can_be_made_main() {
    let ok = |ev: ServerEvent| assert!(matches!(ev, ServerEvent::Ack { .. }), "{ev:?}");
    let mut h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[reply:One.]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    let kid = c
        .ack_thread(ClientMsg::Checkpoint {
            attachments: Vec::new(),
            parent: root.clone(),
            at: None,
            text: "the other way".into(),
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    assert!(!c.wait_turn(&kid).await);
    ok(c.request(ClientMsg::SetMain {
        thread: kid.clone(),
        on: true,
    })
    .await);
    assert_eq!(
        h.daemon.thread(&root).unwrap().main_branch,
        Some(kid.clone())
    );
    h.restart().await;
    let mut c = h.client().await;
    assert_eq!(
        h.daemon.thread(&root).unwrap().main_branch,
        Some(kid.clone()),
        "stored"
    );
    let reply = c
        .open(&root)
        .await
        .into_iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap();
    let passage = c.ack_thread(fork_msg(&root, &reply, "One", "why?")).await;
    let ev = c
        .request(ClientMsg::SetMain {
            thread: passage,
            on: true,
        })
        .await;
    assert!(matches!(ev, ServerEvent::Error { .. }), "{ev:?}");
    ok(c.request(ClientMsg::SetMain {
        thread: kid.clone(),
        on: false,
    })
    .await);
    assert_eq!(h.daemon.thread(&root).unwrap().main_branch, None);
}

/// Editing a prompt rewinds the same thread (SPEC §6.2c): the prompt and
/// everything after it are replaced, in the same session, and no branch is
/// made. Also after the idle process was stopped, and for the first prompt.
#[tokio::test]
async fn edits_rewrite_the_thread_in_place() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[reply:One.]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    for text in ["second [[reply:Two.]]", "third [[reply:Three.]]"] {
        c.request(ClientMsg::SendMessage {
            refine: false,
            attachments: Vec::new(),
            thread: root.clone(),
            text: text.into(),
        })
        .await;
        assert!(!c.wait_turn(&root).await);
    }
    let session = h.daemon.thread(&root).unwrap().session_id;
    let before = c.open(&root).await;
    let prompt = |msgs: &[Message], text: &str| {
        msgs.iter()
            .find(|m| m.role == Role::User && m.markdown.starts_with(text))
            .unwrap()
            .uuid
            .clone()
    };
    let user_texts = |msgs: &[Message]| -> Vec<String> {
        msgs.iter()
            .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
            .map(|m| m.markdown.clone())
            .collect()
    };

    let ack = c
        .request(ClientMsg::EditMessage {
            thread: root.clone(),
            message: prompt(&before, "second"),
            text: "second, edited".into(),
        })
        .await;
    assert!(matches!(ack, ServerEvent::Ack { .. }), "{ack:?}");
    assert!(!c.wait_turn(&root).await);
    let after = c.open(&root).await;
    assert_eq!(
        user_texts(&after),
        ["first [[reply:One.]]", "second, edited"]
    );
    let replies = assistant_text(&after);
    assert_eq!(replies[0], "One.");
    assert!(replies[1].contains("I see 2 user texts"), "{replies:?}");
    // Same thread, same session; nothing new in the tree.
    let (threads, _) = c.snapshot().await;
    assert_eq!(threads.len(), 1);
    assert_eq!(h.daemon.thread(&root).unwrap().session_id, session);
    // Clients holding the old transcript got the new end.
    assert_eq!(c.transcripts[&root], after);

    // The first prompt, with the idle process stopped: resumed, rewound.
    c.request(ClientMsg::SetSetting {
        key: "idle_timeout_secs".into(),
        value: "0".into(),
    })
    .await;
    for _ in 0..100 {
        if h.daemon.live_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.daemon.live_count(), 0);
    c.request(ClientMsg::SetSetting {
        key: "idle_timeout_secs".into(),
        value: "300".into(),
    })
    .await;
    let ack = c
        .request(ClientMsg::EditMessage {
            thread: root.clone(),
            message: prompt(&after, "first"),
            text: "a new start".into(),
        })
        .await;
    assert!(matches!(ack, ServerEvent::Ack { .. }), "{ack:?}");
    assert!(!c.wait_turn(&root).await);
    let fresh = c.open(&root).await;
    assert_eq!(user_texts(&fresh), ["a new start"]);
    assert!(assistant_text(&fresh)[0].contains("I see 1 user texts"));
    assert_eq!(h.daemon.thread(&root).unwrap().session_id, session);
}

/// An edit is refused while a turn runs, when a branch starts in the part
/// it would replace, and when `claude` can't rewind; the thread is then
/// left as it was.
#[tokio::test]
async fn edits_that_cannot_be_made_in_place() {
    let h = Harness::with_config(|cfg| {
        cfg.claude
            .extra_env
            .push(("FAKE_CLAUDE_REFUSE_CONTROL".into(), "1".into()))
    })
    .await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[reply:One.]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "second [[reply:Two words.]]".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    let msgs = c.open(&root).await;
    let first = msgs
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap()
        .uuid
        .clone();
    let edit = |text: &str| ClientMsg::EditMessage {
        thread: root.clone(),
        message: first.clone(),
        text: text.into(),
    };

    // claude refuses (an older CLI): told, and nothing changed.
    let ack = c.request(edit("refused")).await;
    assert!(matches!(ack, ServerEvent::Ack { .. }), "{ack:?}");
    wait_thread_error(&mut c, &root, "Could not edit").await;
    c.wait_thread(&root, |t| t.state == ThreadState::Idle).await;
    assert_eq!(c.open(&root).await, msgs);

    // A running turn.
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "third [[slow]]".into(),
    })
    .await;
    match c.request(edit("too soon")).await {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::Busy),
        other => panic!("expected Busy, got {other:?}"),
    }
    c.request(ClientMsg::Interrupt {
        thread: root.clone(),
    })
    .await;
    c.wait_turn(&root).await;

    // A branch anchored after the edited prompt.
    let two = msgs.iter().find(|m| m.markdown == "Two words.").unwrap();
    let kid = c.ack_thread(fork_msg(&root, two, "words", "why?")).await;
    assert!(!c.wait_turn(&kid).await);
    match c.request(edit("would orphan")).await {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::Unanchorable),
        other => panic!("expected Unanchorable, got {other:?}"),
    }
    // The branch's own first prompt isn't edited in place either.
    let kid_msgs = c.open(&kid).await;
    let q = kid_msgs.iter().find(|m| m.role == Role::User).unwrap();
    match c
        .request(ClientMsg::EditMessage {
            thread: kid.clone(),
            message: q.uuid.clone(),
            text: "other question".into(),
        })
        .await
    {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected BadRequest, got {other:?}"),
    }
}

/// "Branch from here" right after sending a message: `claude` has not
/// recorded that message yet, so the parent's transcript still ends with
/// the turn before. The branch must still start after the turn the message
/// starts, as it does once that turn shows.
#[cfg(unix)]
#[tokio::test]
async fn a_checkpoint_right_after_a_message_follows_its_turn() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[reply:One.]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    let pid = live_settings(&mut c, &root).await["pid"].clone();
    // Holds claude still, so that it records the message only once the
    // branch has been asked for.
    let signal = |sig: &str| {
        let sent = std::process::Command::new("kill")
            .args([sig, pid.as_str()])
            .status()
            .unwrap();
        assert!(sent.success(), "kill {sig} {pid}");
    };
    signal("-STOP");
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "third [[reply:Three.]]".into(),
    })
    .await;
    let late = c
        .ack_thread(ClientMsg::Checkpoint {
            attachments: Vec::new(),
            parent: root.clone(),
            at: None,
            text: "after three".into(),
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    let recorded = c.open(&root).await;
    signal("-CONT");
    assert!(
        !recorded.iter().any(|m| m.markdown.starts_with("third")),
        "claude recorded the message before the branch was asked for"
    );
    let waiting = h.daemon.thread(&late).unwrap().anchor.unwrap();
    assert!(waiting.fork_at_uuid.is_none(), "{waiting:?}");

    assert!(!c.wait_turn(&root).await);
    c.wait_thread(&late, |t| t.anchor.as_ref().unwrap().fork_at_uuid.is_some())
        .await;
    assert!(!c.wait_turn(&late).await);
    let m = c.open(&late).await;
    let reply = assistant_text(&m)[0];
    assert!(reply.contains("I see 4 user texts"), "{reply}");
    assert!(reply.contains("third [[reply:Three.]]"), "{reply}");
    // Its anchor, unknown while it waited, is in that turn.
    assert!(waiting.message_uuid.is_empty(), "{waiting:?}");
    let parent = c.open(&root).await;
    let three = parent.iter().find(|m| m.markdown == "Three.").unwrap();
    let anchor = h.daemon.thread(&late).unwrap().anchor.unwrap();
    assert_eq!(anchor.message_uuid, three.uuid);
    assert_eq!(
        assistant_text(&parent).last(),
        Some(&"Three."),
        "the parent goes on"
    );
}

/// An agent asking several permissions at once (parallel subagents): each
/// is shown in turn, a client connecting meanwhile sees the one showing,
/// and the thread waits until the last is answered.
#[tokio::test]
async fn simultaneous_permission_requests_are_asked_in_turn() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "both [[tools:touch a|touch b]]", "default").await;
    let first = c.pending_permission(&root).await;
    assert_eq!(first.summary, "Bash: touch a");

    // A client connecting now (a reconnect) is shown the first.
    let mut c2 = h.client().await;
    let (threads, _) = c2.snapshot().await;
    let t = threads.iter().find(|t| t.id == root).unwrap();
    assert_eq!(t.state, ThreadState::NeedsInput);
    assert_eq!(t.pending.as_ref().map(|p| &p.id), Some(&first.id));

    c2.request(ClientMsg::AnswerPermission {
        thread: root.clone(),
        req_id: first.id.clone(),
        allow: true,
        updated_input: None,
        message: None,
    })
    .await;
    // The second takes its place: the thread still waits on the user.
    let t = c2
        .wait_thread(&root, |t| {
            t.pending.as_ref().is_some_and(|p| p.id != first.id)
        })
        .await;
    assert_eq!(t.state, ThreadState::NeedsInput);
    let second = t.pending.unwrap();
    assert_eq!(second.summary, "Bash: touch b");

    c2.request(ClientMsg::AnswerPermission {
        thread: root.clone(),
        req_id: second.id,
        allow: false,
        updated_input: None,
        message: Some("not b".into()),
    })
    .await;
    assert!(!c2.wait_turn(&root).await);
    let t = h.daemon.thread(&root).unwrap();
    assert!(t.pending.is_none());
    let msgs = c2.open(&root).await;
    assert!(msgs.iter().any(|m| matches!(
        m.kind,
        MessageKind::ToolResult {
            is_error: false,
            ..
        }
    ) && m.markdown == "fake output of `touch a`"));
    assert!(msgs.iter().any(
        |m| matches!(m.kind, MessageKind::ToolResult { is_error: true, .. })
            && m.markdown == "not b"
    ));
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
        refine: false,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "fine now".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    c.wait_thread(&root, |t| t.state == ThreadState::Idle && t.error.is_none())
        .await;

    // Crash → error with stderr, and the turn ends (clients drop what it
    // streamed).
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "[[crash]]".into(),
    })
    .await;
    assert!(c.wait_turn(&root).await, "a crash ends the turn as failed");
    let t = c
        .wait_thread(&root, |t| t.state == ThreadState::Error)
        .await;
    assert!(t.error.unwrap().contains("simulated crash"));
    // ...and resumes on the next message.
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "continue".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
}

/// Send now on a queued message steers it into the running turn. Sent
/// during the final reply, `claude` gives it a turn of its own right
/// after, which Burrow folds into the running turn; the rest stay queued
/// behind it, in order.
#[tokio::test]
async fn a_queued_message_can_be_sent_now() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "go [[slow]]", "auto").await;
    c.wait_for(|e| matches!(e, ServerEvent::Delta { thread, .. } if *thread == root))
        .await;
    for text in ["one", "two", "three"] {
        c.request(ClientMsg::SendMessage {
            refine: false,
            attachments: Vec::new(),
            thread: root.clone(),
            text: text.into(),
        })
        .await;
    }
    let t = c.wait_thread(&root, |t| t.queued.len() == 3).await;
    assert!(t.steerable, "Claude Code takes messages into its turn");
    let three = t.queued[2].id.clone();
    match c
        .request(ClientMsg::SendQueuedNow {
            thread: root.clone(),
            id: three.clone(),
        })
        .await
    {
        ServerEvent::Ack { .. } => {}
        other => panic!("expected Ack, got {other:?}"),
    }
    // Out of the queue at once, and not sent again.
    let t = c.wait_thread(&root, |t| t.queued.len() == 2).await;
    assert!(t.queued.iter().all(|q| q.id != three));
    // The running turn (with "three" folded in), then one per queued message.
    for _ in 0..3 {
        assert!(!c.wait_turn(&root).await);
    }
    let t = c.wait_thread(&root, |t| t.state == ThreadState::Idle).await;
    assert!(t.queued.is_empty() && t.error.is_none());
    let msgs = c.open(&root).await;
    let prompts: Vec<&str> = msgs
        .iter()
        .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .map(|m| m.markdown.as_str())
        .collect();
    assert_eq!(prompts, ["go [[slow]]", "three", "one", "two"]);
    assert_eq!(c.turns[&root].len(), 3, "three turns, not four");
    assert!(
        !msgs
            .iter()
            .any(|m| m.markdown.starts_with("[Request interrupted")),
        "the turn was not stopped"
    );
    // Gone already: refused.
    match c
        .request(ClientMsg::SendQueuedNow {
            thread: root.clone(),
            id: three,
        })
        .await
    {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
        other => panic!("expected NotFound, got {other:?}"),
    }
}

/// A message steered in while a tool runs joins the turn at its next step:
/// the reply after the tool sees it, the transcript shows it in that turn
/// (written as Claude Code writes a mid-turn message), and the turn isn't
/// stopped.
#[tokio::test]
async fn a_steered_message_joins_the_running_turn() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[tool:echo hi]]", "default").await;
    let t = c.wait_thread(&root, |t| t.pending.is_some()).await;
    let req = t.pending.unwrap();
    for text in ["later", "steer me"] {
        c.request(ClientMsg::SendMessage {
            refine: false,
            attachments: Vec::new(),
            thread: root.clone(),
            text: text.into(),
        })
        .await;
    }
    let t = c.wait_thread(&root, |t| t.queued.len() == 2).await;
    c.request(ClientMsg::SendQueuedNow {
        thread: root.clone(),
        id: t.queued[1].id.clone(),
    })
    .await;
    let t = c.wait_thread(&root, |t| t.queued.len() == 1).await;
    assert_eq!(t.queued[0].text, "later");
    c.request(ClientMsg::AnswerPermission {
        thread: root.clone(),
        req_id: req.id,
        allow: true,
        updated_input: None,
        message: None,
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    assert!(!c.wait_turn(&root).await, "then the one still queued");
    c.wait_thread(&root, |t| {
        t.state == ThreadState::Idle && t.queued.is_empty()
    })
    .await;
    let msgs = c.open(&root).await;
    let prompts: Vec<(&str, bool)> = msgs
        .iter()
        .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .map(|m| (m.markdown.as_str(), m.unanchorable.is_some()))
        .collect();
    assert_eq!(
        prompts,
        [
            ("first [[tool:echo hi]]", false),
            ("steer me", true),
            ("later", false)
        ]
    );
    let first_reply = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.markdown.starts_with("Fake reply"))
        .unwrap();
    assert!(
        first_reply.markdown.contains("| steer me]"),
        "the turn's reply saw it: {}",
        first_reply.markdown
    );
}

/// Messages sent mid-turn wait on the thread, where clients see them and
/// can take one back before it goes out; the rest go out in order, one turn
/// each.
#[tokio::test]
async fn queued_messages_are_listed_and_can_be_removed() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "go [[slow]]", "auto").await;
    c.wait_for(|e| matches!(e, ServerEvent::Delta { thread, .. } if *thread == root))
        .await;
    for text in ["one", "two", "three"] {
        c.request(ClientMsg::SendMessage {
            refine: false,
            attachments: Vec::new(),
            thread: root.clone(),
            text: text.into(),
        })
        .await;
    }
    let t = c.wait_thread(&root, |t| t.queued.len() == 3).await;
    let texts: Vec<&str> = t.queued.iter().map(|q| q.text.as_str()).collect();
    assert_eq!(texts, ["one", "two", "three"]);
    let two = t.queued[1].id.clone();
    match c
        .request(ClientMsg::RemoveQueued {
            thread: root.clone(),
            id: two.clone(),
        })
        .await
    {
        ServerEvent::Ack { .. } => {}
        other => panic!("expected Ack, got {other:?}"),
    }
    let t = c.wait_thread(&root, |t| t.queued.len() == 2).await;
    assert!(t.queued.iter().all(|q| q.id != two));
    // Gone already: refused, so a client knows it can't take it back.
    match c
        .request(ClientMsg::RemoveQueued {
            thread: root.clone(),
            id: two,
        })
        .await
    {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
        other => panic!("expected NotFound, got {other:?}"),
    }
    for _ in 0..3 {
        assert!(!c.wait_turn(&root).await);
    }
    let t = c.wait_thread(&root, |t| t.state == ThreadState::Idle).await;
    assert!(t.queued.is_empty());
    let msgs = c.open(&root).await;
    let prompts: Vec<&str> = msgs
        .iter()
        .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .map(|m| m.markdown.as_str())
        .collect();
    assert_eq!(prompts, ["go [[slow]]", "one", "three"]);
}

/// Stop drops what was queued behind the turn: nothing goes out after it.
#[tokio::test]
async fn interrupt_drops_the_queue() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "go [[slow]]", "auto").await;
    c.wait_for(|e| matches!(e, ServerEvent::Delta { thread, .. } if *thread == root))
        .await;
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "later".into(),
    })
    .await;
    c.wait_thread(&root, |t| t.queued.len() == 1).await;
    c.request(ClientMsg::Interrupt {
        thread: root.clone(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    let t = c.wait_thread(&root, |t| t.state == ThreadState::Idle).await;
    assert!(t.queued.is_empty());
    // No turn for "later".
    let quiet = c.events_during(Duration::from_millis(500)).await;
    assert!(
        !quiet
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnComplete { thread, .. } if *thread == root)),
        "{quiet:?}"
    );
    let msgs = c.open(&root).await;
    assert!(!msgs.iter().any(|m| m.markdown == "later"));
}

#[tokio::test]
async fn marked_branches_conclude_for_their_parent() {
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
    // The branch was told it is one, in a note its view takes out.
    let first = c
        .open(&child)
        .await
        .into_iter()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .unwrap();
    assert!(first.is_fork_prompt, "{first:?}");
    assert_eq!(first.markdown, "tell me about beta");
    assert!(
        first
            .note
            .as_deref()
            .is_some_and(|n| n.contains("side branch")),
        "{first:?}"
    );

    // Only a branch can be marked.
    assert!(matches!(
        c.request(ClientMsg::SetMarked {
            thread: root.clone(),
            on: true
        })
        .await,
        ServerEvent::Error {
            code: ErrorCode::BadRequest,
            ..
        }
    ));
    // Marking one without a conclusion asks for it, as a turn of its own.
    assert!(matches!(
        c.request(ClientMsg::SetMarked {
            thread: child.clone(),
            on: true
        })
        .await,
        ServerEvent::Ack { .. }
    ));
    let t = c.wait_thread(&child, |t| t.conclusion.is_some()).await;
    assert!(t.marked && t.concluding.is_none(), "{t:?}");
    let conclusion = t.conclusion.unwrap();
    assert!(!conclusion.stale);
    let msgs = c.open(&child).await;
    assert!(
        msgs.iter()
            .any(|m| m.role == Role::User && m.markdown == proto::CONCLUDE_PROMPT)
    );
    let last = msgs
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap();
    assert_eq!(last.uuid, conclusion.message_uuid);
    assert_eq!(last.markdown, conclusion.text);

    // The parent's next message carries it in full, once.
    let send = |text: &str| ClientMsg::SendMessage {
        thread: root.clone(),
        text: text.into(),
        attachments: vec![],
        refine: false,
    };
    c.request(send("what now")).await;
    c.wait_turn(&root).await;
    let msgs = c.open(&root).await;
    let asked = msgs
        .iter()
        .rev()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .unwrap();
    assert_eq!(asked.markdown, "what now");
    let note = asked.note.clone().unwrap();
    assert!(
        note.contains(&child) && note.contains("Its conclusion:"),
        "{note}"
    );
    assert!(note.contains(conclusion.text.trim()), "{note}");
    c.request(send("and then")).await;
    c.wait_turn(&root).await;
    let msgs = c.open(&root).await;
    let note = msgs
        .iter()
        .rev()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .and_then(|m| m.note.clone())
        .unwrap();
    assert!(
        note.contains("unchanged") && !note.contains("Its conclusion:"),
        "{note}"
    );

    // An ordinary turn outdates the conclusion.
    c.request(ClientMsg::SendMessage {
        thread: child.clone(),
        text: "one more thing".into(),
        attachments: vec![],
        refine: false,
    })
    .await;
    c.wait_thread(&child, |t| t.conclusion.as_ref().is_some_and(|c| c.stale))
        .await;
    // Concluding during a turn waits for it, and so does the parent.
    c.request(ClientMsg::SendMessage {
        thread: child.clone(),
        text: "slowly [[slow]]".into(),
        attachments: vec![],
        refine: false,
    })
    .await;
    c.wait_thread(&child, |t| t.state == ThreadState::Running)
        .await;
    c.request(ClientMsg::Conclude {
        thread: child.clone(),
    })
    .await;
    c.wait_thread(&child, |t| t.concluding == Some(proto::Concluding::Waiting))
        .await;
    c.request(send("now with the new one")).await;
    let t = c.wait_thread(&root, |t| !t.queued.is_empty()).await;
    assert_eq!(t.state, ThreadState::Idle, "it waits, not for a turn");
    c.wait_thread(&child, |t| {
        t.conclusion.as_ref().is_some_and(|c| !c.stale) && t.concluding.is_none()
    })
    .await;
    c.wait_thread(&root, |t| t.queued.is_empty()).await;
    c.wait_turn(&root).await;
    let msgs = c.open(&root).await;
    let asked = msgs
        .iter()
        .rev()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .unwrap();
    assert_eq!(asked.markdown, "now with the new one");
    assert!(asked.note.as_deref().unwrap().contains("Its conclusion:"));

    // A message refining it makes its reply the conclusion.
    let before = h.daemon.thread(&child).unwrap().conclusion.unwrap();
    c.request(ClientMsg::SendMessage {
        thread: child.clone(),
        text: "shorter".into(),
        attachments: vec![],
        refine: true,
    })
    .await;
    let after = c
        .wait_thread(&child, |t| {
            t.conclusion
                .as_ref()
                .is_some_and(|c| c.message_uuid != before.message_uuid)
        })
        .await
        .conclusion
        .unwrap();
    assert!(!after.stale);
    // Unmarked: the parent hears nothing.
    c.request(ClientMsg::SetMarked {
        thread: child.clone(),
        on: false,
    })
    .await;
    c.wait_thread(&child, |t| !t.marked).await;
    c.request(send("quiet")).await;
    c.wait_turn(&root).await;
    let msgs = c.open(&root).await;
    let asked = msgs
        .iter()
        .rev()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .unwrap();
    assert_eq!(asked.markdown, "quiet");
    assert!(asked.note.is_none());
}

#[tokio::test]
async fn reroll_and_settings() {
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
        refine: false,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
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

/// Context use: reported live (the window from the turn's result), and
/// read back from the transcript after a restart.
#[tokio::test]
async fn context_use_is_reported_and_read_back() {
    let mut h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "hello", "auto").await;
    c.wait_turn(&root).await;
    // fake-claude's messages took in 100 tokens and wrote 20.
    let want = burrow_protocol::ContextUsage {
        used: 120,
        window: Some(200_000),
    };
    for _ in 0..50 {
        if h.daemon.thread(&root).unwrap().context == Some(want) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.daemon.thread(&root).unwrap().context, Some(want));
    h.restart().await;
    let mut c = h.client().await;
    c.open(&root).await;
    // Not stored: read from the transcript again (in this test process
    // the window is still known from the result).
    assert_eq!(h.daemon.thread(&root).unwrap().context, Some(want));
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
    c.request(ClientMsg::CreateTopic {
        name: "Garden".into(),
        threads: vec![root.clone()],
    })
    .await;
    let other = new_root(&mut c, &h, "loose q", "default").await;
    c.wait_turn(&other).await;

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
    assert_eq!(
        names,
        vec![
            "burrow_search",
            "burrow_sessions",
            "burrow_tree",
            "burrow_read_thread",
            "burrow_read_conclusion",
            "burrow_topics",
            "burrow_topic"
        ]
    );
    let text = |v: serde_json::Value| {
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let topics = text(call!(serde_json::json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"burrow_topics","arguments":{}}})).await);
    assert!(topics.contains("name=\"Garden\" sessions=1"), "{topics}");
    assert!(
        topics.contains("* topic="),
        "this one's is marked: {topics}"
    );
    assert!(topics.contains("1 sessions have no topic"), "{topics}");
    for arg in [
        serde_json::json!({}),
        serde_json::json!({"topic": "garden"}),
    ] {
        let topic = text(call!(serde_json::json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"burrow_topic","arguments":arg}})).await);
        assert!(
            topic.contains(&format!("* id={root}")) && topic.contains("branches=1"),
            "{topic}"
        );
        assert!(topic.contains(&format!("branch id={child}")), "{topic}");
        assert!(!topic.contains(&other), "{topic}");
    }
    let none = text(call!(serde_json::json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"burrow_topic","arguments":{"topic":"none"}}})).await);
    assert!(none.contains(&format!("- id={other}")), "{none}");
    // Another session's tree and transcript.
    let tree = text(call!(serde_json::json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"burrow_tree","arguments":{"id": other}}})).await);
    assert!(
        tree.contains(&format!("- id={other}")) && !tree.contains(&root),
        "{tree}"
    );
    let read = text(call!(serde_json::json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"burrow_read_thread","arguments":{"id": other}}})).await);
    assert!(read.contains("User: loose q"), "{read}");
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
        refine: false,
        attachments: Vec::new(),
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
async fn the_permission_mode_changes_the_live_process() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    // Auto still routes prompts to Burrow, so a switch to Ask can ask.
    let root = new_root(&mut c, &h, "first [[settings]]", "auto").await;
    assert!(!c.wait_turn(&root).await);
    let first = reported_settings(&mut c, &root).await;
    assert_eq!(first["mode"], "auto");

    let set = |mode: Option<&str>| ClientMsg::SetPermissionMode {
        thread: root.clone(),
        mode: mode.map(str::to_string),
    };
    c.request(set(Some("default"))).await;
    let s = live_settings(&mut c, &root).await;
    assert_eq!(s["mode"], "default");
    assert_eq!(s["pid"], first["pid"], "same process");
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "[[tool:touch x]]".into(),
    })
    .await;
    c.wait_thread(&root, |t| t.state == ThreadState::NeedsInput)
        .await;
    c.request(ClientMsg::Interrupt {
        thread: root.clone(),
    })
    .await;
    c.wait_turn(&root).await;

    // Plan; the agent leaving it by itself (an approved plan) shows on
    // the thread.
    c.request(set(Some("plan"))).await;
    let s = live_settings(&mut c, &root).await;
    assert_eq!((s["mode"].as_str(), &s["pid"]), ("plan", &first["pid"]));
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "go [[leave-plan]]".into(),
    })
    .await;
    assert!(!c.wait_turn(&root).await);
    let s = live_settings(&mut c, &root).await;
    assert_eq!(s["mode"], "default");
    c.wait_thread(&root, |t| t.permission_mode.as_deref() == Some("default"))
        .await;

    // Only the agent's own modes.
    match c.request(set(Some("allow-all"))).await {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected an error, got {other:?}"),
    }

    // Back to Claude Code's own default: no live way, so a restart
    // without `--permission-mode`.
    c.request(set(Some("inherit"))).await;
    assert_eq!(h.daemon.thread(&root).unwrap().permission_mode, None);
    let s = live_settings(&mut c, &root).await;
    assert_eq!(s["mode"], "default");
    assert_ne!(s["pid"], first["pid"], "restarted");
}

#[tokio::test]
async fn a_refused_permission_mode_restarts_with_it() {
    let h = Harness::with_config(|cfg| {
        cfg.claude
            .extra_env
            .push(("FAKE_CLAUDE_REFUSE_CONTROL".into(), "1".into()))
    })
    .await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[settings]]", "default").await;
    assert!(!c.wait_turn(&root).await);
    let first = reported_settings(&mut c, &root).await;
    c.request(ClientMsg::SetPermissionMode {
        thread: root.clone(),
        mode: Some("plan".into()),
    })
    .await;
    wait_thread_error(&mut c, &root, "could not switch the permission mode").await;
    let s = live_settings(&mut c, &root).await;
    assert_eq!(s["mode"], "plan");
    assert_ne!(s["pid"], first["pid"], "restarted with the flag");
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
        refine: false,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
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
        topic: None,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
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
            refine: false,
            attachments: Vec::new(),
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
            topic: None,
            attachments: Vec::new(),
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
            attachments: Vec::new(),
            parent: root.clone(),
            at: None,
            text: "next [[settings]]".into(),
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    for b in [&child, &checkpoint] {
        assert!(h.daemon.thread(b).unwrap().ultracode);
        assert!(!c.wait_turn(b).await);
        assert_eq!(reported_settings(&mut c, b).await["ultracode"], "true");
    }

    // Turned off mid-turn: applied when the turn ends, before the held message.
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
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

/// Attached images go to the model as image blocks (not paths), other
/// files as paths after the text; the transcript lists the images, and
/// clients fetch them (or thumbnails) by message and index. Attachments
/// stay with a queued reply, and a message may be only images.
#[tokio::test]
async fn images_go_to_the_model_and_come_back() {
    use base64::Engine;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let h = Harness::new().await;
    let mut c = h.client().await;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        64,
        32,
        image::Rgb([200, 30, 30]),
    ))
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .unwrap();
    let mut paths = Vec::new();
    for (name, data) in [("red.png", b64(&png)), ("notes.txt", b64(b"hello"))] {
        let req = ClientMsg::Upload {
            name: name.into(),
            data,
        };
        match c.request(req).await {
            ServerEvent::Uploaded { path, .. } => paths.push(path),
            other => panic!("expected Uploaded, got {other:?}"),
        }
    }
    let [image, notes] = <[String; 2]>::try_from(paths).unwrap();

    // Refused before anything starts: not a file on the daemon's machine.
    let bad = ClientMsg::NewSession {
        topic: None,
        attachments: vec!["red.png".into()],
        cwd: h.cwd(),
        text: "what is this?".into(),
        model: None,
        effort: None,
        permission_mode: Some("auto".into()),
        ultracode: false,
        backend: None,
    };
    match c.request(bad).await {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected BadRequest, got {other:?}"),
    }

    let root = c
        .ack_thread(ClientMsg::NewSession {
            topic: None,
            attachments: vec![image.clone(), notes.clone()],
            cwd: h.cwd(),
            text: "what is this? [[slow]]".into(),
            model: None,
            effort: None,
            permission_mode: Some("auto".into()),
            ultracode: false,
            backend: None,
        })
        .await;
    // While it runs: an image-only reply waits in the queue, with its file.
    c.wait_for(|e| matches!(e, ServerEvent::Delta { thread, .. } if *thread == root))
        .await;
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: vec![image.clone()],
        thread: root.clone(),
        text: String::new(),
    })
    .await;
    let t = c.wait_thread(&root, |t| t.queued.len() == 1).await;
    assert_eq!(t.queued[0].attachments, std::slice::from_ref(&image));
    assert!(!c.wait_turn(&root).await);
    assert!(!c.wait_turn(&root).await);

    let msgs = c.open(&root).await;
    let prompts: Vec<&Message> = msgs
        .iter()
        .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .collect();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    let first = prompts[0];
    assert_eq!(first.images.len(), 1);
    assert_eq!(first.images[0].media_type, "image/png");
    assert!(first.markdown.starts_with("what is this?"));
    assert!(
        first.markdown.contains(&format!("- {notes}")),
        "{}",
        first.markdown
    );
    assert!(!first.markdown.contains("red.png"), "images go as images");
    // Only an image: no "[image]" text.
    assert_eq!(prompts[1].markdown, "");
    assert_eq!(prompts[1].images.len(), 1);
    // The session file has the image block itself.
    let sid = c.wait_thread(&root, |_| true).await.session_id;
    let raw = std::fs::read_to_string(session_file(&h, &sid)).unwrap();
    assert!(raw.contains(&b64(&png)));

    let get = |index: u32, max_px: Option<u32>| ClientMsg::GetImage {
        thread: root.clone(),
        message: first.uuid.clone(),
        index,
        max_px,
    };
    match c.request(get(0, None)).await {
        ServerEvent::Image {
            media_type, data, ..
        } => {
            assert_eq!(media_type, "image/png");
            assert_eq!(data, b64(&png));
        }
        other => panic!("expected Image, got {other:?}"),
    }
    match c.request(get(0, Some(16))).await {
        ServerEvent::Image { data, max_px, .. } => {
            assert_eq!(max_px, Some(16));
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap();
            let thumb = image::load_from_memory(&bytes).unwrap();
            assert_eq!((thumb.width(), thumb.height()), (16, 8));
        }
        other => panic!("expected Image, got {other:?}"),
    }
    match c.request(get(1, None)).await {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
        other => panic!("expected NotFound, got {other:?}"),
    }
}

/// Image files a reply shows with `![alt](path)` come from the daemon's
/// disk: by absolute path or relative to the session's folder, scaled, and
/// afresh when written again. Nothing but images is served.
#[tokio::test]
async fn linked_images_are_read_from_disk() {
    use base64::Engine;
    let h = Harness::new().await;
    let mut c = h.client().await;
    let cwd = std::path::PathBuf::from(h.cwd());
    let write = |w: u32, hgt: u32| {
        image::RgbImage::from_pixel(w, hgt, image::Rgb([9, 9, 9]))
            .save(cwd.join("shot 1.png"))
            .unwrap()
    };
    write(64, 32);
    std::fs::write(cwd.join("secret.txt"), "no").unwrap();
    std::fs::write(cwd.join("fake.png"), "not a png").unwrap();
    let root = new_root(&mut c, &h, "hello", "auto").await;
    let get = |src: &str, max_px| ClientMsg::GetLinkedImage {
        thread: root.clone(),
        src: src.into(),
        max_px,
    };
    let size = |ev: ServerEvent| match ev {
        ServerEvent::LinkedImage { data, .. } => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap();
            let i = image::load_from_memory(&bytes).unwrap();
            (i.width(), i.height())
        }
        other => panic!("expected LinkedImage, got {other:?}"),
    };
    let abs = cwd.join("shot 1.png").display().to_string();
    assert_eq!(size(c.request(get(&abs, None)).await), (64, 32));
    assert_eq!(
        size(c.request(get("shot%201.png", Some(16))).await),
        (16, 8)
    );
    write(20, 40);
    assert_eq!(size(c.request(get("./shot 1.png", None)).await), (20, 40));
    for (src, want) in [
        ("gone.png", ErrorCode::NotFound),
        ("secret.txt", ErrorCode::BadRequest),
        ("fake.png", ErrorCode::BadRequest),
        ("https://x.org/a.png", ErrorCode::BadRequest),
    ] {
        match c.request(get(src, None)).await {
            ServerEvent::Error { code, .. } => assert_eq!(code, want, "{src}"),
            other => panic!("{src}: expected an error, got {other:?}"),
        }
    }
}

/// Background tasks (SPEC §6.8b) are listed on their thread from start to
/// end. While they run the idle reaper leaves `claude` alone (they would
/// die with it); when they end, the turn Claude Code starts by itself to
/// report them runs like any other, and the process is reaped after.
#[tokio::test]
async fn background_tasks_are_listed_and_keep_claude_alive() {
    use burrow_protocol::{TaskKind, TaskStatus};
    let h = Harness::new().await;
    let mut c = h.client().await;
    // Stop idle processes at once.
    c.request(ClientMsg::SetSetting {
        key: "idle_timeout_secs".into(),
        value: "0".into(),
    })
    .await;
    let root = new_root(&mut c, &h, "go [[background:3000]]", "auto").await;
    let t = c.wait_thread(&root, |t| t.tasks.len() == 2).await;
    let kinds: Vec<_> = t.tasks.iter().map(|t| (t.kind, t.status)).collect();
    assert_eq!(
        kinds,
        [
            (TaskKind::Bash, TaskStatus::Running),
            (TaskKind::Workflow, TaskStatus::Running)
        ]
    );
    assert!(!c.wait_turn(&root).await);
    // Progress goes out at most once a second: it comes.
    let t = c
        .wait_thread(&root, |t| {
            t.state == ThreadState::Idle && t.tasks.get(1).is_some_and(|w| !w.phases.is_empty())
        })
        .await;
    let w = &t.tasks[1];
    assert_eq!(w.workflow.as_deref(), Some("fake-flow"));
    assert_eq!((w.phases[0].running, w.phases[0].total), (1, 1));
    assert_eq!(w.up_next().as_deref(), Some("Report"));
    assert_eq!(w.agents[0].label, "look:a");
    // Past the idle timeout, the tasks still run: claude stays.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(h.daemon.live_count(), 1, "reaped with tasks running");

    // They end, and Claude reports back in a turn of its own.
    let t = c
        .wait_thread(&root, |t| t.tasks.iter().all(|t| !t.is_running()))
        .await;
    assert!(
        t.tasks
            .iter()
            .all(|t| t.status == TaskStatus::Completed && t.ended_at.is_some())
    );
    assert!(
        t.tasks[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("exit code 0")
    );
    c.wait_thread(&root, |t| t.state == ThreadState::Running)
        .await;
    assert!(!c.wait_turn(&root).await);
    c.wait_thread(&root, |t| t.state == ThreadState::Idle).await;
    let msgs = c.open(&root).await;
    let notices = msgs
        .iter()
        .filter(|m| m.kind == MessageKind::Notice && m.markdown.contains("exit code 0"))
        .count();
    assert_eq!(notices, 1, "the report's prompt is a notice: {msgs:#?}");
    assert_eq!(assistant_text(&msgs).len(), 2);
    for _ in 0..50 {
        if h.daemon.live_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.daemon.live_count(), 0, "reaped once the tasks are over");
    // Still listed, as finished, after the process went.
    assert_eq!(h.daemon.thread(&root).unwrap().tasks.len(), 2);
}

/// The agent's plan (its to-do list) goes on its thread as the stream
/// brings it, and comes back from the transcript once the thread is read
/// after a restart.
#[tokio::test]
async fn the_plan_comes_live_and_back_from_the_transcript() {
    use burrow_protocol::{PlanStatus, plan_current, plan_progress};
    let mut h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "plan it [[todo]]", "auto").await;
    let t = c.wait_thread(&root, |t| !t.plan.is_empty()).await;
    assert_eq!(plan_progress(&t.plan), (1, 3));
    assert_eq!(
        plan_current(&t.plan).map(|s| s.label()),
        Some("Fixing the bug")
    );
    assert!(!c.wait_turn(&root).await);

    h.restart().await;
    let mut c = h.client().await;
    c.open(&root).await;
    let t = c.wait_thread(&root, |t| !t.plan.is_empty()).await;
    let got: Vec<_> = t.plan.iter().map(|s| (s.text.as_str(), s.status)).collect();
    assert_eq!(
        got,
        [
            ("Read the code", PlanStatus::Completed),
            ("Fix the bug", PlanStatus::InProgress),
            ("Run the tests", PlanStatus::Pending)
        ]
    );
}

/// A running background task stops on its own (`StopTask`, Claude Code's
/// `stop_task`), the others running on; a subagent's trace is read from
/// its transcript beside the session's (`ReadTrace`).
#[tokio::test]
async fn a_task_stops_alone_and_a_subagent_trace_reads() {
    use burrow_protocol::{TaskKind, TaskStatus, features};
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "go [[background:4000]]", "auto").await;
    let t = c.wait_thread(&root, |t| t.tasks.len() == 2).await;
    assert!(!c.wait_turn(&root).await);
    let bash = t.tasks[0].id.clone();
    assert_eq!(t.tasks[0].kind, TaskKind::Bash);
    match c
        .request(ClientMsg::StopTask {
            thread: root.clone(),
            task: bash.clone(),
        })
        .await
    {
        ServerEvent::Ack { .. } => {}
        other => panic!("expected an ack, got {other:?}"),
    }
    let t = c
        .wait_thread(&root, |t| t.tasks[0].status == TaskStatus::Stopped)
        .await;
    assert!(t.tasks[1].is_running(), "the workflow runs on");
    let ServerEvent::Snapshot { features, .. } = h.daemon.snapshot() else {
        unreachable!()
    };
    assert!(features.iter().any(|f| f == features::STOP_TASK));
    match c
        .request(ClientMsg::StopTask {
            thread: "nope".into(),
            task: bash,
        })
        .await
    {
        ServerEvent::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
        other => panic!("expected NotFound, got {other:?}"),
    }

    // A subagent's transcript, as Claude Code writes it.
    let sid = h.daemon.thread(&root).unwrap().session_id;
    let dir = session_file(&h, &sid).with_extension("").join("subagents");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("agent-a9.jsonl"),
        [
            r#"{"type":"user","uuid":"s1","parentUuid":null,"isSidechain":true,"agentId":"a9","message":{"role":"user","content":"Map the storage layer."}}"#,
            r#"{"type":"assistant","uuid":"s2","parentUuid":"s1","isSidechain":true,"agentId":"a9","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"It is SQLite."}]}}"#,
        ]
        .join("\n"),
    )
    .unwrap();
    // Answered with a Trace, to this connection only.
    let mut read = async |from| {
        c.send(ClientMsg::ReadTrace {
            thread: root.clone(),
            task: "a9".into(),
            from,
        })
        .await;
        loop {
            if let ServerEvent::Trace { from, messages, .. } = c.recv().await {
                break (from, messages);
            }
        }
    };
    let (from, messages) = read(0).await;
    assert_eq!(from, 0);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].markdown, "It is SQLite.");
    let (from, messages) = read(1).await;
    assert_eq!((from, messages.len()), (1, 1));
    // Past its end: read again whole.
    assert_eq!(read(9).await.0, 0);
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

/// A mirrored session whose file Claude Code deleted (its cleanup of old
/// sessions) says so instead of opening empty, until the file is back.
#[tokio::test]
async fn a_deleted_mirrored_session_says_so() {
    let h = Harness::with_config(|c| c.mirror_sessions = true).await;
    let mut c = h.client().await;
    let a = uuid::Uuid::new_v4().to_string();
    outside_turn(&h, &a, false, "outside [[reply:Answer A.]]").await;
    wait_session(&mut c, &a, |_| true).await;
    let file = session_file(&h, &a);
    let saved = std::fs::read(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    let t = wait_session(&mut c, &a, |t| t.state == ThreadState::Error).await;
    assert!(t.error.unwrap().contains("no longer has this session"));
    std::fs::write(&file, saved).unwrap();
    let t = wait_session(&mut c, &a, |t| t.state == ThreadState::Idle).await;
    assert_eq!(t.error, None);
}

/// Records the files any process opens under a directory.
struct SessionOpens {
    opened: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
    _watcher: notify::RecommendedWatcher,
}

fn is_session_file(p: &std::path::Path) -> bool {
    p.extension().is_some_and(|e| e == "jsonl")
}

impl SessionOpens {
    fn watch(dir: &std::path::Path) -> Self {
        use notify::Watcher;
        use notify::event::{AccessKind, EventKind};
        let opened = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = opened.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && matches!(ev.kind, EventKind::Access(AccessKind::Open(_)))
            {
                seen.lock().unwrap().extend(ev.paths);
            }
        })
        .unwrap();
        watcher
            .watch(dir, notify::RecursiveMode::Recursive)
            .unwrap();
        SessionOpens {
            opened,
            _watcher: watcher,
        }
    }

    /// Session file opens since the last call.
    fn take(&self) -> usize {
        self.take_until_now(None).len()
    }

    /// The session files opened since the last call. With `marker` (a file
    /// in a watched dir that neither the daemon nor this counts as a
    /// session) it first opens that file and waits until the open is seen:
    /// inotify reports events in order, so every earlier open was seen too.
    fn take_until_now(&self, marker: Option<&std::path::Path>) -> Vec<PathBuf> {
        if let Some(m) = marker {
            std::fs::write(m, "").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !self.opened.lock().unwrap().iter().any(|p| p == m) {
                assert!(std::time::Instant::now() < deadline, "marker open not seen");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        std::mem::take(&mut *self.opened.lock().unwrap())
            .into_iter()
            .filter(|p| is_session_file(p))
            .collect()
    }
}

/// The daemon's own reads of a session file must not count as changes:
/// that made it re-read an open thread's file every 150 ms, forever.
#[tokio::test]
async fn a_changed_session_is_read_once() {
    let h = Harness::with_config(|c| c.mirror_sessions = true).await;
    let mut c = h.client().await;
    let a = uuid::Uuid::new_v4().to_string();
    outside_turn(&h, &a, false, "first outside [[reply:Answer A.]]").await;
    let mirrored = wait_session(&mut c, &a, |_| true).await.id;
    let native = new_root(&mut c, &h, "native [[reply:Native.]]", "auto").await;
    c.wait_turn(&native).await;
    c.open(&native).await;
    let before = c.open(&mirrored).await.len();
    let opens = SessionOpens::watch(&h.claude_dir.join("projects"));

    // Continued in Claude Code: the open transcript follows...
    outside_turn(&h, &a, true, "second outside [[reply:Answer B.]]").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while c.transcripts[&mirrored].len() <= before {
        assert!(tokio::time::Instant::now() < deadline, "not refreshed");
        c.recv().await;
    }
    // ...and once the refresh and the mirror sync are done, nothing reads
    // the files again or sends anything.
    c.events_during(Duration::from_millis(1500)).await;
    assert!(opens.take() > 0, "the change was read");
    let late = c.events_during(Duration::from_secs(1)).await;
    assert!(late.is_empty(), "{late:?}");
    assert_eq!(opens.take(), 0, "session files read again without a change");
}

/// One answered prompt of a synthetic Claude Code session, as JSONL lines.
/// `n` numbers the turn: its uuids are `u<n>` and `a<n>`, its minute `n`
/// (after 10:00).
fn session_turn(sid: &str, cwd: &str, n: u32, parent: Option<&str>, prompt: &str) -> String {
    let (hour, minute) = (10 + n / 60, n % 60);
    let rec = |kind: &str, uuid: String, parent: Option<String>, message: serde_json::Value| {
        serde_json::json!({
            "parentUuid": parent,
            "isSidechain": false,
            "cwd": cwd,
            "sessionId": sid,
            "type": kind,
            "uuid": uuid,
            "timestamp": format!("2026-11-30T{hour:02}:{minute:02}:00.000Z"),
            "message": message,
        })
        .to_string()
    };
    let user = rec(
        "user",
        format!("u{n}"),
        parent.map(str::to_string),
        serde_json::json!({"role": "user", "content": prompt}),
    );
    let reply = rec(
        "assistant",
        format!("a{n}"),
        Some(format!("u{n}")),
        serde_json::json!({
            "id": format!("msg{n}"),
            "role": "assistant",
            "content": [{"type": "text", "text": format!("Reply {n}.")}],
        }),
    );
    format!("{user}\n{reply}\n")
}

/// Starts a daemon on `cfg` and runs `f` with it, on a runtime of its own.
/// Dropping the runtime at the end stops the daemon, its watcher included,
/// as the end of the process would.
fn with_daemon<T>(cfg: DaemonConfig, f: impl AsyncFnOnce(&Daemon) -> T) -> T {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let d = Daemon::start(cfg).await.unwrap();
        f(&d).await
    })
}

/// Waits until `pred` holds for the daemon's mirrored threads, and returns
/// them by session id.
async fn mirrored(d: &Daemon, pred: impl Fn(&[Thread]) -> bool) -> Vec<Thread> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let mut threads: Vec<Thread> = d
            .snapshot_threads()
            .into_iter()
            .filter(|t| t.imported)
            .collect();
        threads.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        if pred(&threads) {
            return threads;
        }
        assert!(tokio::time::Instant::now() < deadline, "{threads:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// (session id, cwd, title, updated_at, message_count) by session id.
type Listed = Vec<(String, String, String, i64, u32)>;

/// The import list, as the summaries it was made from.
async fn importable(d: &Daemon) -> Listed {
    let mut out: Listed = d
        .list_importable(None)
        .await
        .unwrap()
        .into_iter()
        .flat_map(|p| p.sessions)
        .map(|s| (s.session_id, s.cwd, s.title, s.updated_at, s.message_count))
        .collect();
    out.sort();
    out
}

/// Session summaries are stored: a restart reads only the session files
/// that changed while burrowd was down, and shows the same threads.
#[test]
fn a_restart_reads_only_the_sessions_that_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let claude_dir = tmp.path().join("claude");
    let projects = claude_dir.join("projects");
    let (one, two) = ("/work/one", "/work/two");
    let write = |cwd: &str, sid: &str, body: &str| {
        let dir = projects.join(burrow_adapter::claude::cwd_slug(cwd));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{sid}.jsonl"));
        std::fs::write(&path, body).unwrap();
        path
    };
    let mut ids: Vec<String> = (0..3).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    ids.sort();
    let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
    write(one, a, &session_turn(a, one, 1, None, "Alpha question"));
    let two_turns = session_turn(b, one, 2, None, "Beta question")
        + &session_turn(b, one, 3, Some("a2"), "Beta again");
    write(one, b, &two_turns);
    let changed = write(two, c, &session_turn(c, two, 4, None, "Gamma question"));
    let config = || {
        let mut cfg = daemon_config(data_dir.clone(), claude_dir.clone());
        cfg.mirror_sessions = true;
        cfg
    };

    let (threads, listed) = with_daemon(config(), async |d| {
        let threads = mirrored(d, |t| t.len() == 3).await;
        (threads, importable(d).await)
    });
    assert_eq!(listed[1].2, "Beta question");
    assert_eq!(listed[1].4, 2);

    // While burrowd is down, one session goes on and is renamed.
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&changed)
            .unwrap();
        write!(
            f,
            "{}",
            session_turn(c, two, 5, Some("a4"), "Gamma follow-up")
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"custom-title","customTitle":"Gamma renamed","sessionId":"{c}"}}"#
        )
        .unwrap();
    }
    let opens = SessionOpens::watch(&projects);
    let marker = projects
        .join(burrow_adapter::claude::cwd_slug(one))
        .join("marker.txt");

    let (threads2, listed2) = with_daemon(config(), async |d| {
        // The startup sync is done once the changed session's thread moved.
        let threads = mirrored(d, |t| {
            t.len() == 3 && t[2].updated_at > threads[2].updated_at
        })
        .await;
        (threads, importable(d).await)
    });
    // Only the changed file was read.
    assert_eq!(
        opens.take_until_now(Some(&marker)),
        std::slice::from_ref(&changed)
    );
    // The same threads, the changed one moved up.
    let key = |t: &Thread| (t.id.clone(), t.session_id.clone(), t.created_at);
    assert_eq!(
        threads.iter().map(key).collect::<Vec<_>>(),
        threads2.iter().map(key).collect::<Vec<_>>()
    );
    assert_eq!(threads[..2], threads2[..2]);
    // The same summaries for the unchanged sessions; the changed one's are
    // new, and all of them equal a fresh read of the files.
    assert_eq!(listed[..2], listed2[..2]);
    assert_eq!(listed2[2].2, "Gamma renamed");
    assert_eq!(listed2[2].4, 2);
    let fresh = burrow_adapter::claude::ClaudeAdapter::new(config().claude);
    let mut fresh: Listed = fresh
        .scan_sessions()
        .into_iter()
        .map(|s| (s.session_id, s.cwd, s.title, s.updated_at, s.message_count))
        .collect();
    fresh.sort();
    assert_eq!(listed2, fresh);

    // The second run stored what it read: a third reads nothing.
    let opens = SessionOpens::watch(&projects);
    let listed3 = with_daemon(config(), async |d| importable(d).await);
    assert_eq!(opens.take_until_now(Some(&marker)), Vec::<PathBuf>::new());
    assert_eq!(listed3, fresh);
}

/// Transcript events reach only the connections that have the thread open;
/// the daemon keeps its copy of a transcript only while one does.
#[tokio::test]
async fn transcript_updates_reach_only_connections_with_the_thread_open() {
    let is_transcript_event = |e: &ServerEvent| {
        matches!(
            e,
            ServerEvent::Transcript { .. }
                | ServerEvent::MessagesAppended { .. }
                | ServerEvent::TranscriptTail { .. }
        )
    };
    let h = Harness::new().await;
    let mut a = h.client().await;
    let mut b = h.client().await;
    let root = new_root(&mut a, &h, "first [[reply:One.]]", "auto").await;
    assert!(!a.wait_turn(&root).await);
    assert_eq!(h.daemon.open_transcripts(), 0, "nobody opened it yet");
    a.open(&root).await;
    assert_eq!(h.daemon.open_transcripts(), 1);
    // Closing a thread it doesn't have open is harmless (the web client's
    // heartbeat closes "-").
    for t in [root.as_str(), "-"] {
        assert!(matches!(
            b.request(ClientMsg::CloseThread { thread: t.into() }).await,
            ServerEvent::Ack { .. }
        ));
    }
    assert_eq!(h.daemon.open_transcripts(), 1);

    a.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "second [[reply:Two.]]".into(),
    })
    .await;
    assert!(!a.wait_turn(&root).await);
    assert!(assistant_text(&a.transcripts[&root]).contains(&"Two."));
    // b saw both turns end, but none of the transcript updates.
    assert!(!b.wait_turn(&root).await);
    assert!(!b.wait_turn(&root).await);
    assert!(
        b.seen
            .iter()
            .any(|e| matches!(e, ServerEvent::Delta { thread, .. } if *thread == root)),
        "deltas still reach every connection"
    );
    assert!(!b.seen.iter().any(is_transcript_event), "{:?}", b.seen);

    // b opens it, a closes it: now only b follows it.
    b.open(&root).await;
    a.request(ClientMsg::CloseThread {
        thread: root.clone(),
    })
    .await;
    assert_eq!(h.daemon.open_transcripts(), 1);
    let closed_at = a.seen.len();
    b.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "third [[reply:Three.]]".into(),
    })
    .await;
    assert!(!b.wait_turn(&root).await);
    assert!(!a.wait_turn(&root).await);
    assert!(!a.seen[closed_at..].iter().any(is_transcript_event));
    let followed = b.transcripts[&root].clone();
    assert!(assistant_text(&followed).contains(&"Three."));
    assert_eq!(
        followed,
        b.open(&root).await,
        "updates add up to a fresh copy"
    );

    // A connection that goes away closes what it had open.
    drop(b);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while h.daemon.open_transcripts() > 0 {
        assert!(tokio::time::Instant::now() < deadline, "copy kept");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// When the end of a transcript changes (a reply redone), connections get
/// only the new end; a transcript that changes from its start comes whole.
#[tokio::test]
async fn a_rewritten_end_sends_only_the_new_tail() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "first [[reply:One.]]", "auto").await;
    c.wait_turn(&root).await;
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "second [[reply:Two.]]".into(),
    })
    .await;
    c.wait_turn(&root).await;
    let old = c.open(&root).await;
    let file = session_file(&h, &h.daemon.thread(&root).unwrap().session_id);
    let records: Vec<serde_json::Value> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let append = |rec: serde_json::Value| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(f, "{rec}").unwrap();
    };

    // The last reply, redone: a sibling record with other text.
    let mut redo = records
        .iter()
        .rev()
        .find(|r| r["type"] == "assistant")
        .unwrap()
        .clone();
    redo["uuid"] = uuid::Uuid::new_v4().to_string().into();
    redo["message"]["id"] = "msg_redo".into();
    redo["message"]["content"][0]["text"] = "Two, again.".into();
    append(redo);
    let ev = c
        .wait_for(|e| matches!(e, ServerEvent::TranscriptTail { thread, .. } if *thread == root))
        .await;
    let ServerEvent::TranscriptTail { from, messages, .. } = ev else {
        unreachable!()
    };
    let from = from as usize;
    assert!(0 < from && from < old.len(), "{from} of {}", old.len());
    assert_eq!(assistant_text(&messages), ["Two, again."]);
    let followed = c.transcripts[&root].clone();
    assert_eq!(followed[..from], old[..from]);
    assert_eq!(followed, c.open(&root).await);

    // A new first record: nothing in common, the whole transcript.
    let mut restart = records
        .iter()
        .find(|r| r["type"] == "user")
        .unwrap()
        .clone();
    restart["uuid"] = uuid::Uuid::new_v4().to_string().into();
    restart["parentUuid"] = serde_json::Value::Null;
    restart["message"]["content"] = "Starting over".into();
    append(restart);
    let ev = c
        .wait_for(|e| {
            matches!(e, ServerEvent::Transcript { thread, messages }
                | ServerEvent::TranscriptTail { thread, messages, .. }
                if *thread == root && messages.iter().any(|m| m.markdown == "Starting over"))
        })
        .await;
    let ServerEvent::Transcript { messages, .. } = ev else {
        panic!("expected a whole transcript, got {ev:?}")
    };
    assert_eq!(messages.len(), 1, "{messages:?}");
}

/// Appends `text` to a session file, as Claude Code does.
fn append(path: &std::path::Path, text: &str) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

/// A mirrored session written to while its first viewer's open reads it:
/// the open copy still gets what that read missed, with no further write.
#[tokio::test]
async fn a_write_during_the_first_open_reaches_the_open_copy() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let h = Harness::with_config(|c| c.mirror_sessions = true).await;
    let mut c = h.client().await;
    // A long session, so that reading it takes a while.
    let cwd = h.cwd();
    let sid = uuid::Uuid::new_v4().to_string();
    let dir = h
        .claude_dir
        .join("projects")
        .join(burrow_adapter::claude::cwd_slug(&cwd));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{sid}.jsonl"));
    let turns = 1500;
    let filler = "lorem ipsum dolor sit amet ".repeat(20);
    let body: String = (1..=turns)
        .map(|n| {
            let parent = (n > 1).then(|| format!("a{}", n - 1));
            let prompt = format!("Question {n}: {filler}");
            session_turn(&sid, &cwd, n, parent.as_deref(), &prompt)
        })
        .collect();
    std::fs::write(&file, body).unwrap();
    let id = wait_session(&mut c, &sid, |_| true).await.id;

    // As soon as the daemon opens the file to read it, Claude Code goes on.
    let more = session_turn(
        &sid,
        &cwd,
        turns + 1,
        Some(&format!("a{turns}")),
        "Asked during the open",
    );
    let appended = std::sync::Arc::new(AtomicBool::new(false));
    let _watcher = {
        use notify::Watcher;
        use notify::event::{AccessKind, EventKind};
        let (file, appended) = (file.clone(), appended.clone());
        let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && matches!(ev.kind, EventKind::Access(AccessKind::Open(_)))
                && ev.paths.contains(&file)
                && !appended.swap(true, Ordering::SeqCst)
            {
                append(&file, &more);
            }
        })
        .unwrap();
        w.watch(&dir, notify::RecursiveMode::NonRecursive).unwrap();
        w
    };
    let reply = c.open(&id).await.len();
    assert!(
        appended.load(Ordering::SeqCst),
        "the daemon's open not seen"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !c.transcripts[&id]
        .iter()
        .any(|m| m.markdown == "Asked during the open")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the open copy missed the write (it has {} messages, the reply had {reply})",
            c.transcripts[&id].len()
        );
        let _ = tokio::time::timeout_at(deadline, c.recv()).await;
    }
}

/// Puts the current dir back when dropped.
struct CurrentDir(PathBuf);

impl Drop for CurrentDir {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

/// `CLAUDE_CONFIG_DIR` may be relative (to burrowd's cwd): changes in it
/// still reach the daemon, and the sessions Burrow runs (in their own cwd)
/// are written there too.
#[tokio::test]
async fn a_relative_claude_dir_is_watched() {
    let cwd = "/work/rel";
    let write = |claude_dir: &std::path::Path, n: u32| {
        let dir = claude_dir
            .join("projects")
            .join(burrow_adapter::claude::cwd_slug(cwd));
        std::fs::create_dir_all(&dir).unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        let prompt = format!("Question {n}");
        let body = session_turn(&sid, cwd, n, None, &prompt);
        std::fs::write(dir.join(format!("{sid}.jsonl")), body).unwrap();
    };
    // Every other test uses absolute paths only.
    let _back = CurrentDir(std::env::current_dir().unwrap());
    let h = Harness::with_config(|c| {
        c.mirror_sessions = true;
        let abs = c.claude.config_dir.take().unwrap();
        // Found by the startup sync: once it shows, that sync is done.
        write(&abs, 1);
        // The same dir, relative to the current dir.
        std::env::set_current_dir(abs.parent().unwrap()).unwrap();
        c.claude.config_dir = Some(PathBuf::from("claude"));
    })
    .await;
    mirrored(&h.daemon, |t| t.len() == 1).await;
    // Written now, it can only be found through the watcher.
    write(&h.claude_dir, 2);
    mirrored(&h.daemon, |t| t.len() == 2).await;
    // A session Burrow runs.
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "hi [[reply:Hello from claude.]]", "auto").await;
    c.wait_turn(&root).await;
    let msgs = c.open(&root).await;
    assert_eq!(assistant_text(&msgs), ["Hello from claude."]);
    assert!(
        !h.cwd.join("claude").exists(),
        "written under the session's cwd"
    );
}

/// Renames made while burrowd is down: Claude Code's is followed, while one
/// made in Burrow before stays, even though the session went on meanwhile.
#[test]
fn renames_made_while_burrowd_is_down() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let claude_dir = tmp.path().join("claude");
    let cwd = "/work/one";
    let dir = claude_dir
        .join("projects")
        .join(burrow_adapter::claude::cwd_slug(cwd));
    std::fs::create_dir_all(&dir).unwrap();
    let mut ids: Vec<String> = (0..2).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    ids.sort();
    let (a, b) = (&ids[0], &ids[1]);
    let file = |sid: &str| dir.join(format!("{sid}.jsonl"));
    std::fs::write(file(a), session_turn(a, cwd, 1, None, "Alpha question")).unwrap();
    std::fs::write(file(b), session_turn(b, cwd, 2, None, "Beta question")).unwrap();
    let config = || {
        let mut cfg = daemon_config(data_dir.clone(), claude_dir.clone());
        cfg.mirror_sessions = true;
        cfg
    };

    with_daemon(config(), async |d| {
        let threads = mirrored(d, |t| t.len() == 2).await;
        let rename = ClientMsg::SetTitle {
            thread: threads[1].id.clone(),
            title: "Renamed in Burrow".into(),
        };
        let mut none = d.subscriptions();
        d.handle(
            ClientEnvelope {
                req: None,
                msg: rename,
            },
            &mut none,
        )
        .await;
    });

    // While burrowd is down, a is renamed in Claude Code and b goes on.
    let title = serde_json::json!({
        "type": "custom-title",
        "customTitle": "Renamed in Claude Code",
        "sessionId": a,
    });
    append(&file(a), &format!("{title}\n"));
    append(&file(b), &session_turn(b, cwd, 3, Some("a2"), "Beta again"));

    let threads = with_daemon(config(), async |d| {
        // At least one sync has run since the start once this returns.
        d.sync_sessions().await.unwrap();
        mirrored(d, |t| t.len() == 2).await
    });
    let titles: Vec<_> = threads.iter().map(|t| t.title.as_deref()).collect();
    assert_eq!(
        titles,
        [Some("Renamed in Claude Code"), Some("Renamed in Burrow")]
    );
}

/// A connection too slow to keep up gets a fresh Snapshot, then only what
/// happens after it: the older events still on the bus are in it already.
#[tokio::test]
async fn a_lagging_connection_gets_nothing_older_than_its_resync() {
    let h = Harness::new().await;
    let mut slow = h.client().await;
    let mut none = h.daemon.subscriptions();
    let set = |key: &str, value: String| ClientEnvelope {
        req: None,
        msg: ClientMsg::SetSetting {
            key: key.into(),
            value,
        },
    };
    // A message larger than the socket buffers, which `slow` doesn't read
    // yet, holds up its connection...
    h.daemon
        .handle(set("zz_big", "x".repeat(8 << 20)), &mut none)
        .await;
    h.daemon
        .handle(set("zz_big", String::new()), &mut none)
        .await;
    // ...while more events than the bus keeps go by.
    for i in 0..5000 {
        h.daemon.handle(set("zz", i.to_string()), &mut none).await;
    }
    let zz = |settings: &[(String, String)]| {
        settings
            .iter()
            .find(|(k, _)| k == "zz")
            .map_or(-1, |(_, v)| v.parse::<i64>().unwrap())
    };
    let resynced = loop {
        if let ServerEvent::Snapshot { settings, .. } = slow.recv().await {
            break zz(&settings);
        }
    };
    let older: Vec<i64> = slow
        .events_during(Duration::from_millis(500))
        .await
        .iter()
        .filter_map(|e| match e {
            ServerEvent::Settings { settings } => Some(zz(settings)),
            _ => None,
        })
        .filter(|&v| v < resynced)
        .collect();
    assert!(
        older.is_empty(),
        "{} events older than the Snapshot ({resynced}) after it: {:?}…",
        older.len(),
        &older[..older.len().min(5)]
    );
}

/// A connection that opens a thread while a reply streams (a client that
/// reconnected mid-reply) gets the block so far, then its deltas: the whole
/// reply, not one that starts mid-sentence.
#[tokio::test]
async fn a_thread_opened_mid_reply_gets_the_block_so_far() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "go [[reply:Ready.]]", "auto").await;
    c.wait_turn(&root).await;
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: "[[slow]]".into(),
    })
    .await;
    // A few words in, another client opens the thread.
    let mut words = 0;
    while words < 5 {
        if let ServerEvent::Delta { thread, .. } = c.recv().await
            && thread == root
        {
            words += 1;
        }
    }
    let mut late = h.client().await;
    late.send(ClientMsg::OpenThread {
        thread: root.clone(),
    })
    .await;
    let mut streamed: std::collections::HashMap<String, String> = Default::default();
    loop {
        match late.recv().await {
            ServerEvent::Streaming { thread, blocks } if thread == root => {
                for b in blocks {
                    streamed.insert(b.live_id, b.text);
                }
            }
            ServerEvent::Delta {
                thread,
                live_id,
                text,
                ..
            } if thread == root => streamed.entry(live_id).or_default().push_str(&text),
            ServerEvent::TurnComplete { thread, .. } if thread == root => break,
            _ => {}
        }
    }
    let msgs = late.open(&root).await;
    let reply = assistant_text(&msgs).last().unwrap().trim().to_string();
    assert!(reply.starts_with("Fake reply"), "{reply:?}");
    assert!(
        streamed.values().any(|t| t.trim() == reply),
        "streamed {streamed:?}, recorded {reply:?}"
    );
}

/// A connection that lagged once is resynced once, although events keep
/// coming while its resync reads and sends the transcripts it has open:
/// it catches up with the bus first. After it, a thread it has open streams
/// on, and no block its fresh copy holds streams again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lagging_connection_is_resynced_once_while_events_flow() {
    let h = Harness::with_config(|c| c.mirror_sessions = true).await;
    let mut none = h.daemon.subscriptions();
    let mut slow = h.client().await;
    // A long session it has open: a few MB to read and send.
    let cwd = h.cwd();
    let sid = uuid::Uuid::new_v4().to_string();
    let dir = h
        .claude_dir
        .join("projects")
        .join(burrow_adapter::claude::cwd_slug(&cwd));
    std::fs::create_dir_all(&dir).unwrap();
    let filler = "lorem ipsum dolor sit amet ".repeat(20);
    let body: String = (1..=3000)
        .map(|n| {
            let parent = (n > 1).then(|| format!("a{}", n - 1));
            let prompt = format!("Question {n}: {filler}");
            session_turn(&sid, &cwd, n, parent.as_deref(), &prompt)
        })
        .collect();
    std::fs::write(dir.join(format!("{sid}.jsonl")), body).unwrap();
    let x = wait_session(&mut slow, &sid, |_| true).await.id;
    let y = new_root(&mut slow, &h, "y [[reply:Y one.]]", "auto").await;
    slow.wait_turn(&y).await;
    slow.open(&x).await;
    slow.open(&y).await;
    // It stops reading: a message larger than the socket buffers holds it
    // up while more events than the bus keeps go by...
    let set = |key: &str, value: String| ClientEnvelope {
        req: None,
        msg: ClientMsg::SetSetting {
            key: key.into(),
            value,
        },
    };
    h.daemon
        .handle(set("zz_big", "x".repeat(8 << 20)), &mut none)
        .await;
    h.daemon
        .handle(set("zz_big", String::new()), &mut none)
        .await;
    for i in 0..5000 {
        h.daemon.handle(set("zz", i.to_string()), &mut none).await;
    }
    // ...and y streams a reply meanwhile, and on after it reads again.
    let send = ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: y.clone(),
        text: "[[thinking]] [[slow]]".into(),
    };
    h.daemon
        .handle(
            ClientEnvelope {
                req: None,
                msg: send,
            },
            &mut none,
        )
        .await;
    let (mut snapshots, mut deltas) = (0, 0);
    let mut again = Vec::new();
    loop {
        match slow.recv().await {
            ServerEvent::Snapshot { .. } => snapshots += 1,
            ServerEvent::Delta {
                thread, live_id, ..
            }
            | ServerEvent::MessageComplete { thread, live_id }
                if thread == y =>
            {
                deltas += 1;
                let held = slow.transcripts[&y].iter().any(|m| {
                    m.api_id
                        .as_ref()
                        .zip(m.block_index)
                        .is_some_and(|(a, i)| burrow_protocol::live_id(a, i) == live_id)
                });
                if held {
                    again.push(live_id);
                }
            }
            ServerEvent::TurnComplete { thread, .. } if thread == y => break,
            _ => {}
        }
    }
    assert_eq!(
        snapshots, 1,
        "resynced {snapshots} times after lagging once"
    );
    assert!(deltas > 0, "y's reply didn't stream after the resync");
    assert!(
        again.is_empty(),
        "blocks streamed after their record: {again:?}"
    );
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
        refine: false,
        attachments: Vec::new(),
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
        refine: false,
        attachments: Vec::new(),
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

/// Archiving hides a thread without deleting anything: mirroring doesn't
/// import its session again, and it comes back by itself when its session
/// moves on in Claude Code or it gets a new prompt in Burrow.
#[tokio::test]
async fn archived_threads_stay_archived_until_used() {
    let h = Harness::with_config(|c| c.mirror_sessions = true).await;
    let mut c = h.client().await;
    let a = uuid::Uuid::new_v4().to_string();
    outside_turn(&h, &a, false, "outside [[reply:Answer A.]]").await;
    let id = wait_session(&mut c, &a, |_| true).await.id;
    let archive = |on: bool| ClientMsg::SetArchived {
        thread: id.clone(),
        archived: on,
    };

    c.request(archive(true)).await;
    c.wait_thread(&id, |t| t.archived).await;
    // Syncs go by: still archived, still one thread for the session.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    h.daemon.sync_sessions().await.unwrap();
    let same: Vec<Thread> = h
        .daemon
        .snapshot_threads()
        .into_iter()
        .filter(|t| t.session_id == a)
        .collect();
    assert_eq!(same.len(), 1, "not imported again");
    assert!(same[0].archived);

    // Going on in Claude Code brings it back.
    outside_turn(&h, &a, true, "again outside").await;
    wait_session(&mut c, &a, |t| !t.archived).await;

    // So does a prompt in Burrow.
    c.request(archive(true)).await;
    c.wait_thread(&id, |t| t.archived).await;
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: id.clone(),
        text: "back in burrow".into(),
    })
    .await;
    c.wait_thread(&id, |t| !t.archived).await;
    c.wait_turn(&id).await;

    // An unknown thread is an error, not a silent no-op.
    let err = c
        .request(ClientMsg::SetArchived {
            thread: "nope".into(),
            archived: true,
        })
        .await;
    assert!(matches!(err, ServerEvent::Error { .. }), "{err:?}");
}

/// A turn cut off by a daemon restart fails with a notice, and Continue
/// (a message to it) resumes its session where it stopped.
#[tokio::test]
async fn a_turn_cut_off_by_a_restart_can_continue() {
    let mut h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "go [[slow]]", "auto").await;
    c.wait_for(|e| matches!(e, ServerEvent::Delta { thread, .. } if *thread == root))
        .await;
    h.restart().await;
    let mut c = h.client().await;
    let t = h.daemon.thread(&root).unwrap();
    assert_eq!(t.state, ThreadState::Error);
    assert!(t.error.as_deref().unwrap().starts_with("Interrupted"));
    assert!(t.can_continue());
    c.request(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: root.clone(),
        text: burrow_protocol::CONTINUE_PROMPT.into(),
    })
    .await;
    c.wait_turn(&root).await;
    let t = h.daemon.thread(&root).unwrap();
    assert_eq!(t.state, ThreadState::Idle);
    assert_eq!(t.error, None);
    let msgs = c.open(&root).await;
    assert!(
        msgs.iter()
            .any(|m| m.role == Role::User && m.markdown == burrow_protocol::CONTINUE_PROMPT)
    );
}

#[tokio::test]
async fn threads_are_named_after_their_first_turn() {
    let h = Harness::new().await;
    let mut c = h.client().await;
    let named = |t: &Thread| t.title_source == TitleSource::Generated;

    let root = new_root(
        &mut c,
        &h,
        "Explain rust lifetimes [[reply:They tie a reference to what it borrows from.]]",
        "auto",
    )
    .await;
    let t = c.wait_thread(&root, named).await;
    assert_eq!(t.title.as_deref(), Some("Explain rust lifetimes Topic"));

    // A branch is named after its passage.
    let msgs = c.open(&root).await;
    let reply = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap()
        .clone();
    let child = c
        .ack_thread(fork_msg(&root, &reply, "a reference to what", "Which one?"))
        .await;
    let b = c.wait_thread(&child, named).await;
    assert_eq!(b.title.as_deref(), Some("a reference to Topic"));

    // A name of the user's own is kept; asking for a new one replaces it.
    c.request(ClientMsg::SetTitle {
        thread: root.clone(),
        title: "Mine".into(),
    })
    .await;
    let t = c
        .wait_thread(&root, |t| t.title_source == TitleSource::User)
        .await;
    assert_eq!(t.title.as_deref(), Some("Mine"));
    c.request(ClientMsg::RegenerateTitle {
        thread: root.clone(),
    })
    .await;
    let t = c.wait_thread(&root, named).await;
    assert_eq!(t.title.as_deref(), Some("Explain rust lifetimes Topic"));
    assert_eq!(
        h.daemon.thread(&root).unwrap().title_source,
        TitleSource::Generated,
        "and it is stored"
    );
}

fn snapshot_of(ev: ServerEvent) -> (Vec<Thread>, Vec<burrow_protocol::Topic>, Vec<String>) {
    match ev {
        ServerEvent::Snapshot {
            threads,
            topics,
            features,
            ..
        } => (threads, topics, features),
        other => panic!("expected a Snapshot, got {other:?}"),
    }
}

/// docs/PROFILES.md: with work windows on, each window lists and starts
/// sessions of its own side only, and neither is sent the other's.
#[tokio::test]
async fn work_windows_keep_to_their_side() {
    // Claude cleared for work, so a work window can run it here.
    let h = Harness::with_config(|cfg| {
        cfg.access = burrowd::access::Access::new(Some(vec!["claude".into()]), true);
    })
    .await;
    let mut hobby = h.client().await;
    let mut work = h.client_with("&profile=work").await;

    let w = new_root(&mut work, &h, "Payroll export", "default").await;
    work.wait_turn(&w).await;
    assert!(h.daemon.thread(&w).unwrap().work);
    let hb = new_root(&mut hobby, &h, "Plant beans", "default").await;
    hobby.wait_turn(&hb).await;
    assert!(!h.daemon.thread(&hb).unwrap().work);

    let ok = |ev: ServerEvent| assert!(matches!(ev, ServerEvent::Ack { .. }), "{ev:?}");
    ok(work
        .request(ClientMsg::CreateTopic {
            name: "Garden".into(),
            threads: vec![w.clone()],
        })
        .await);
    // The same name on the other side is another topic.
    ok(hobby
        .request(ClientMsg::CreateTopic {
            name: "Garden".into(),
            threads: vec![hb.clone()],
        })
        .await);
    let topics = match h.daemon.snapshot() {
        ServerEvent::Snapshot { topics, .. } => topics,
        _ => unreachable!(),
    };
    assert_eq!(topics.len(), 2);
    let work_topic = topics.iter().find(|t| t.work).unwrap().id.clone();
    // A hobby session can't go under a work topic.
    assert!(matches!(
        hobby
            .request(ClientMsg::SetTopic {
                thread: hb.clone(),
                topic: Some(work_topic.clone()),
            })
            .await,
        ServerEvent::Error { .. }
    ));

    // Each window's view: a fresh Snapshot, and what the bus sent it.
    let (threads, topics, features) = snapshot_of(hobby.request_reply(ClientMsg::ListTrees).await);
    assert_eq!(threads.iter().map(|t| &t.id).collect::<Vec<_>>(), [&hb]);
    assert!(topics.iter().all(|t| !t.work) && topics.len() == 1);
    assert!(!features.iter().any(|f| f == "work_window"));
    assert!(
        !hobby.threads.contains_key(&w),
        "the bus told the hobby window of work"
    );
    let (threads, topics, features) = snapshot_of(work.request_reply(ClientMsg::ListTrees).await);
    assert_eq!(threads.iter().map(|t| &t.id).collect::<Vec<_>>(), [&w]);
    assert!(topics.iter().all(|t| t.work) && topics.len() == 1);
    assert!(features.iter().any(|f| f == "work_window"));
    assert!(!work.threads.contains_key(&hb));
    // A checkpoint branch of a work session is work.
    let b = work
        .ack_thread(ClientMsg::Checkpoint {
            parent: w.clone(),
            at: None,
            text: "And the tax side?".into(),
            attachments: vec![],
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    work.wait_turn(&b).await;
    assert!(h.daemon.thread(&b).unwrap().work);
}

/// Either window moves a whole tree to the other side (`SetWork`): it
/// leaves its topic and the window it was in, whatever agent ran it. A topic
/// moves with its sessions (`SetTopicWork`), into one of the same name there.
#[tokio::test]
async fn sessions_and_topics_move_between_work_and_hobby() {
    // Claude isn't cleared: its sessions move to work all the same.
    let h = Harness::with_config(|cfg| {
        cfg.access = burrowd::access::Access::new(None, true);
    })
    .await;
    let mut hobby = h.client().await;
    let mut work = h.client_with("&profile=work").await;
    let (_, _, features) = snapshot_of(hobby.request_reply(ClientMsg::ListTrees).await);
    assert!(features.iter().any(|f| f == "profiles"), "{features:?}");
    let a = new_root(&mut hobby, &h, "CtS conveyor speed", "default").await;
    hobby.wait_turn(&a).await;
    let b = hobby
        .ack_thread(ClientMsg::Checkpoint {
            parent: a.clone(),
            at: None,
            text: "More".into(),
            attachments: vec![],
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    hobby.wait_turn(&b).await;
    let c = new_root(&mut hobby, &h, "CtS belt log", "default").await;
    hobby.wait_turn(&c).await;
    let ok = |ev: ServerEvent| assert!(matches!(ev, ServerEvent::Ack { .. }), "{ev:?}");
    ok(hobby
        .request(ClientMsg::CreateTopic {
            name: "CtS".into(),
            threads: vec![a.clone(), c.clone()],
        })
        .await);

    // One session, from the hobby window: its whole tree, out of the topic.
    ok(hobby
        .request(ClientMsg::SetWork {
            thread: b.clone(),
            work: true,
        })
        .await);
    for id in [&a, &b] {
        let t = h.daemon.thread(id).unwrap();
        assert!(t.work && t.topic.is_none(), "{t:?}");
    }
    while hobby.threads.contains_key(&a) || hobby.threads.contains_key(&b) {
        hobby.recv().await;
    }
    while !(work.threads.contains_key(&a) && work.threads.contains_key(&b)) {
        work.recv().await;
    }

    // A whole topic, into the work topic of the same name.
    ok(work
        .request(ClientMsg::CreateTopic {
            name: "cts".into(),
            threads: vec![a.clone()],
        })
        .await);
    let topics = || match h.daemon.snapshot() {
        ServerEvent::Snapshot { topics, .. } => topics,
        _ => unreachable!(),
    };
    let hobby_cts = topics().iter().find(|t| !t.work).unwrap().id.clone();
    let work_cts = topics().iter().find(|t| t.work).unwrap().id.clone();
    ok(hobby
        .request(ClientMsg::SetTopicWork {
            topic: hobby_cts.clone(),
            work: true,
        })
        .await);
    let t = h.daemon.thread(&c).unwrap();
    assert!(
        t.work && t.topic.as_deref() == Some(work_cts.as_str()),
        "{t:?}"
    );
    assert_eq!(topics().len(), 1, "the hobby CtS went into the work one");
    while hobby.threads.contains_key(&c) {
        hobby.recv().await;
    }

    // And back, from the work window: the topic goes over whole.
    ok(work
        .request(ClientMsg::SetTopicWork {
            topic: work_cts.clone(),
            work: false,
        })
        .await);
    let ts = topics();
    assert!(
        ts.len() == 1 && !ts[0].work && ts[0].id == work_cts,
        "{ts:?}"
    );
    for id in [&a, &b, &c] {
        assert!(!h.daemon.thread(id).unwrap().work);
    }
    assert_eq!(
        h.daemon.thread(&a).unwrap().topic.as_deref(),
        Some(work_cts.as_str())
    );
    while work.threads.contains_key(&c) {
        work.recv().await;
    }
    let (threads, topics, _) = snapshot_of(work.request_reply(ClientMsg::ListTrees).await);
    assert!(threads.is_empty() && topics.is_empty());

    // Off without [work].
    let h = Harness::new().await;
    let mut c2 = h.client().await;
    let id = new_root(&mut c2, &h, "Anything", "default").await;
    c2.wait_turn(&id).await;
    assert!(matches!(
        c2.request(ClientMsg::SetWork {
            thread: id,
            work: true
        })
        .await,
        ServerEvent::Error { .. }
    ));
}

/// A work window offers only agents cleared for work: Claude isn't, by
/// default. Without `[work]` there are no work windows at all.
#[tokio::test]
async fn work_windows_refuse_uncleared_agents_and_are_off_by_default() {
    let h = Harness::with_config(|cfg| {
        cfg.access = burrowd::access::Access::new(None, true);
    })
    .await;
    let mut work = h.client_with("&profile=work").await;
    let ev = work
        .request(ClientMsg::NewSession {
            topic: None,
            attachments: Vec::new(),
            cwd: h.cwd(),
            text: "Payroll".into(),
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
            backend: Some("claude".into()),
        })
        .await;
    assert!(
        matches!(&ev, ServerEvent::Error { message, .. } if message.contains("isn't cleared for work")),
        "{ev:?}"
    );
    let (_, _, features) = snapshot_of(work.request_reply(ClientMsg::ListTrees).await);
    assert!(features.iter().any(|f| f == "no_claude"), "{features:?}");

    let h = Harness::new().await;
    let mut c = h.client_with("&profile=work").await;
    let id = new_root(&mut c, &h, "Anything", "default").await;
    c.wait_turn(&id).await;
    // Off: the side is the agent's, and the window lists everything.
    assert!(!h.daemon.thread(&id).unwrap().work);
    let mut other = h.client().await;
    let (threads, _, features) = snapshot_of(other.request_reply(ClientMsg::ListTrees).await);
    assert!(threads.iter().any(|t| t.id == id));
    assert!(!features.iter().any(|f| f == "work_window"));
}

/// docs/PROFILES.md step 4: a session continued on another agent is a new
/// session in the same tree, told where things stand; a work session only
/// goes on with an agent cleared for work.
#[tokio::test]
async fn a_session_continues_on_another_agent() {
    let h = Harness::with_config(|cfg| {
        cfg.access = burrowd::access::Access::new(Some(vec!["claude".into()]), true);
    })
    .await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "Fix the parser", "default").await;
    c.wait_turn(&root).await;
    let id = c
        .ack_thread(ClientMsg::ContinueOn {
            thread: root.clone(),
            backend: "claude".into(),
            text: "Go on with the lexer".into(),
            attachments: vec![],
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    c.wait_turn(&id).await;
    let t = h.daemon.thread(&id).unwrap();
    assert_eq!(t.tree_id, root);
    assert_eq!(t.parent_id.as_deref(), Some(root.as_str()));
    let a = t.anchor.as_ref().unwrap();
    assert!(a.checkpoint && a.handover, "{a:?}");
    assert!(!t.work);
    // Shown as one conversation: the old agent's part, a notice of the
    // switch, then what the user asked; the agent got the whole hand-over.
    let view = c.open(&id).await;
    let users: Vec<_> = view
        .iter()
        .filter(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .map(|m| m.markdown.as_str())
        .collect();
    assert_eq!(
        users,
        ["Fix the parser", "Go on with the lexer"],
        "{view:?}"
    );
    let switch = view
        .iter()
        .position(|m| m.kind == MessageKind::Notice && m.markdown.starts_with("Continued on"))
        .expect("a notice of the switch");
    let asked = view
        .iter()
        .position(|m| m.markdown == "Go on with the lexer")
        .unwrap();
    assert!(switch < asked);
    assert!(view[asked].turn > view[switch].turn);
    // Branching from the old agent's part forks the old session.
    let old_reply = view[..switch]
        .iter()
        .rfind(|m| m.role == Role::Assistant && m.kind == MessageKind::Text)
        .unwrap()
        .uuid
        .clone();
    let b = c
        .ack_thread(ClientMsg::Checkpoint {
            parent: id.clone(),
            at: Some(old_reply),
            text: "Another way".into(),
            attachments: vec![],
            backend: None,
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    c.wait_turn(&b).await;
    assert_eq!(
        h.daemon.thread(&b).unwrap().parent_id.as_deref(),
        Some(root.as_str())
    );
    let file = std::fs::read_to_string(
        burrow_adapter::claude::ClaudeAdapter::new(burrow_adapter::claude::ClaudeConfig {
            config_dir: Some(h.claude_dir.clone()),
            ..Default::default()
        })
        .session_path(std::path::Path::new(&h.cwd()), &t.session_id),
    )
    .unwrap();
    for s in [
        burrow_protocol::HANDOVER_HEAD,
        "Fix the parser",
        &format!("burrow_read_thread(\\\"{root}\\\")"),
    ] {
        assert!(file.contains(s), "{s} not in {file}");
    }

    // A work session can't go on with an agent that isn't cleared.
    let mut work = h.client_with("&profile=work").await;
    let w = new_root(&mut work, &h, "Payroll", "default").await;
    work.wait_turn(&w).await;
    let ev = work
        .request(ClientMsg::ContinueOn {
            thread: w.clone(),
            backend: "antigravity".into(),
            text: String::new(),
            attachments: vec![],
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    assert!(
        matches!(&ev, ServerEvent::Error { message, .. } if message.contains("isn't cleared")),
        "{ev:?}"
    );
    let (_, _, features) = snapshot_of(work.request_reply(ClientMsg::ListTrees).await);
    assert!(features.iter().any(|f| f == "continue_on"));
    assert!(features.iter().any(|f| f == "cleared:claude"));
    assert!(!features.iter().any(|f| f == "cleared:codex"));
}

/// Continuing or branching onto another agent carries the chosen model,
/// effort, permissions and ultracode; cross-agent passage and checkpoint
/// branches hand over the parent's conversation up to the branch point
/// (leaving the parent untouched, even when its own CLI isn't available),
/// strip the handover in the transcript view, and support marking and
/// concluding back to the parent.
#[tokio::test]
async fn cross_agent_switch_options_and_forking() {
    use burrow_adapter::codex::{CodexAdapter, CodexConfig};
    let codex_home = tempfile::tempdir().unwrap();
    let codex_home_path = codex_home.path().to_path_buf();
    let h = Harness::with_config(|cfg| {
        cfg.mirror_sessions = true;
        cfg.codex = Some(CodexConfig {
            home: Some(codex_home_path.clone()),
            ..Default::default()
        });
        cfg.access = burrowd::access::Access::new(Some(vec!["codex".into()]), true);
    })
    .await;
    let mut c = h.client().await;

    // 1. ContinueOn preserves explicit model, effort, permission_mode, ultracode.
    let root = new_root(&mut c, &h, "Initial task", "default").await;
    c.wait_turn(&root).await;
    let cont = c
        .ack_thread(ClientMsg::ContinueOn {
            thread: root.clone(),
            backend: "claude".into(),
            text: "Finish it [[settings]]".into(),
            attachments: vec![],
            model: Some("sonnet".into()),
            effort: Some("high".into()),
            permission_mode: Some("plan".into()),
            ultracode: true,
        })
        .await;
    c.wait_turn(&cont).await;
    let ct = h.daemon.thread(&cont).unwrap();
    assert_eq!(ct.model.as_deref(), Some("sonnet"));
    assert_eq!(ct.effort.as_deref(), Some("high"));
    assert_eq!(ct.permission_mode.as_deref(), Some("plan"));
    assert!(ct.ultracode);
    assert_eq!(reported_settings(&mut c, &cont).await["ultracode"], "true");

    // 2. Seed a two-turn Codex session on disk (no codex CLI needed!) and
    //    mirror it into Burrow.
    let sid = "11111111-2222-3333-4444-555555555555";
    let cwd = h.cwd();
    let codex = CodexAdapter::new(CodexConfig {
        home: Some(codex_home_path.clone()),
        ..Default::default()
    });
    let day = codex.sessions_dir().join("2026/12/24");
    std::fs::create_dir_all(&day).unwrap();
    let rollout = format!(
        "{{\"timestamp\":\"2026-12-24T10:00:00.000Z\",\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid}\",\"cwd\":\"{cwd}\",\"history_mode\":\"paginated\"}}}}\n\
         {{\"timestamp\":\"2026-12-24T10:00:01.000Z\",\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"t1\"}}}}\n\
         {{\"timestamp\":\"2026-12-24T10:00:02.000Z\",\"ordinal\":2,\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"turn_id\":\"t1\",\"item\":{{\"type\":\"UserMessage\",\"id\":\"u1\",\"content\":[{{\"type\":\"text\",\"text\":\"Design the cache\"}}]}}}}}}\n\
         {{\"timestamp\":\"2026-12-24T10:00:03.000Z\",\"ordinal\":3,\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"turn_id\":\"t1\",\"item\":{{\"type\":\"AgentMessage\",\"id\":\"a1\",\"content\":[{{\"type\":\"text\",\"text\":\"Use an LRU cache with TTL.\"}}]}}}}}}\n\
         {{\"timestamp\":\"2026-12-24T10:00:04.000Z\",\"ordinal\":4,\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_complete\",\"turn_id\":\"t1\"}}}}\n\
         {{\"timestamp\":\"2026-12-24T10:01:01.000Z\",\"ordinal\":5,\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"t2\"}}}}\n\
         {{\"timestamp\":\"2026-12-24T10:01:02.000Z\",\"ordinal\":6,\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"turn_id\":\"t2\",\"item\":{{\"type\":\"UserMessage\",\"id\":\"u2\",\"content\":[{{\"type\":\"text\",\"text\":\"Now write benchmarks\"}}]}}}}}}\n\
         {{\"timestamp\":\"2026-12-24T10:01:03.000Z\",\"ordinal\":7,\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"turn_id\":\"t2\",\"item\":{{\"type\":\"AgentMessage\",\"id\":\"a2\",\"content\":[{{\"type\":\"text\",\"text\":\"Benchmarks added for later turn.\"}}]}}}}}}\n\
         {{\"timestamp\":\"2026-12-24T10:01:04.000Z\",\"ordinal\":8,\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_complete\",\"turn_id\":\"t2\"}}}}\n"
    );
    std::fs::write(
        day.join(format!("rollout-2026-12-24T10-00-00-{sid}.jsonl")),
        &rollout,
    )
    .unwrap();
    h.daemon.sync_sessions().await.unwrap();
    let codex_thread = h
        .daemon
        .snapshot_threads()
        .into_iter()
        .find(|t| t.backend == proto::backends::CODEX && t.session_id == sid)
        .expect("mirrored codex thread");
    // Mirrored codex sessions start as work when codex is a work agent;
    // move it to hobby first so branching onto claude is allowed.
    c.request(ClientMsg::SetWork {
        thread: codex_thread.id.clone(),
        work: false,
    })
    .await;
    let codex_view = c.open(&codex_thread.id).await;
    let first_reply = codex_view
        .iter()
        .find(|m| m.markdown.contains("LRU cache"))
        .unwrap()
        .clone();

    // 3. Cross-agent passage fork from turn 1 onto Claude with explicit model/effort.
    let needle = "LRU cache";
    let start = first_reply.markdown.find(needle).unwrap();
    let pfork = c
        .ack_thread(ClientMsg::Fork {
            parent: codex_thread.id.clone(),
            message_uuid: first_reply.uuid.clone(),
            start,
            end: start + needle.len(),
            quote: needle.into(),
            prefix: String::new(),
            suffix: String::new(),
            text: "Review this choice".into(),
            attachments: vec![],
            backend: Some("claude".into()),
            model: Some("haiku".into()),
            effort: Some("low".into()),
            permission_mode: Some("plan".into()),
            ultracode: false,
        })
        .await;
    assert!(!c.wait_turn(&pfork).await);
    let pt = h.daemon.thread(&pfork).unwrap();
    assert_eq!(pt.backend, "claude");
    assert_eq!(pt.model.as_deref(), Some("haiku"));
    assert_eq!(pt.effort.as_deref(), Some("low"));
    assert_eq!(pt.permission_mode.as_deref(), Some("plan"));
    let pa = pt.anchor.as_ref().unwrap();
    assert!(!pa.checkpoint && !pa.handover, "a real passage branch: {pa:?}");

    // The Claude session file got the handover up to turn 1 ONLY (not turn 2!).
    let pfile = std::fs::read_to_string(
        burrow_adapter::claude::ClaudeAdapter::new(burrow_adapter::claude::ClaudeConfig {
            config_dir: Some(h.claude_dir.clone()),
            ..Default::default()
        })
        .session_path(std::path::Path::new(&cwd), &pt.session_id),
    )
    .unwrap();
    assert!(pfile.contains(proto::HANDOVER_HEAD), "{pfile}");
    assert!(pfile.contains("Design the cache"), "{pfile}");
    assert!(pfile.contains("Use an LRU cache with TTL."), "{pfile}");
    assert!(
        !pfile.contains("Benchmarks added for later turn."),
        "must not leak later turns into an earlier-turn branch: {pfile}"
    );
    assert!(
        pfile.contains(&format!("burrow_read_thread(\\\"{}\\\")", codex_thread.id)),
        "{pfile}"
    );

    // The transcript view strips handover, note and quote cleanly.
    let pview = c.open(&pfork).await;
    let first_user = pview
        .iter()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .unwrap();
    assert_eq!(first_user.markdown, "Review this choice");
    assert!(first_user.is_fork_prompt);
    assert!(
        first_user
            .note
            .as_deref()
            .is_some_and(|n| n.contains("side branch"))
    );

    // Real branch powers: it can be concluded and marked for its parent.
    let ev = c
        .request(ClientMsg::SetMarked {
            thread: pfork.clone(),
            on: true,
        })
        .await;
    assert!(matches!(ev, ServerEvent::Ack { .. }), "{ev:?}");
    assert!(!c.wait_turn(&pfork).await);
    assert!(h.daemon.thread(&pfork).unwrap().conclusion.is_some());

    // 4. Cross-agent checkpoint branch at latest turn onto Claude (leaving
    //    the Codex parent completely untouched).
    let cp = c
        .ack_thread(ClientMsg::Checkpoint {
            parent: codex_thread.id.clone(),
            at: None,
            text: "Take over implementation while Codex is offline".into(),
            attachments: vec![],
            backend: Some("claude".into()),
            model: Some("opus".into()),
            effort: Some("medium".into()),
            permission_mode: Some("default".into()),
            ultracode: false,
        })
        .await;
    assert!(!c.wait_turn(&cp).await);
    let cpt = h.daemon.thread(&cp).unwrap();
    assert_eq!(cpt.backend, "claude");
    assert_eq!(cpt.model.as_deref(), Some("opus"));
    assert_eq!(cpt.effort.as_deref(), Some("medium"));
    let cpa = cpt.anchor.as_ref().unwrap();
    assert!(cpa.checkpoint && !cpa.handover, "a real checkpoint branch: {cpa:?}");
    let cpview = c.open(&cp).await;
    let cp_user = cpview
        .iter()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .unwrap();
    assert_eq!(
        cp_user.markdown,
        "Take over implementation while Codex is offline"
    );
    assert!(!cp_user.is_fork_prompt);
    assert!(
        cp_user
            .note
            .as_deref()
            .is_some_and(|n| n.contains("one direction"))
    );
    // The latest-turn checkpoint handover saw turn 2 too.
    let cpfile = std::fs::read_to_string(
        burrow_adapter::claude::ClaudeAdapter::new(burrow_adapter::claude::ClaudeConfig {
            config_dir: Some(h.claude_dir.clone()),
            ..Default::default()
        })
        .session_path(std::path::Path::new(&cwd), &cpt.session_id),
    )
    .unwrap();
    assert!(cpfile.contains("Benchmarks added for later turn."), "{cpfile}");

    // The Codex parent stayed completely untouched.
    assert_eq!(
        c.open(&codex_thread.id).await.len(),
        codex_view.len(),
        "parent transcript untouched"
    );

    // 5. Work clearance is enforced on cross-agent Checkpoint/Fork too:
    //    `claude` is not cleared in this harness's work config (only `codex`).
    c.request(ClientMsg::SetWork {
        thread: codex_thread.id.clone(),
        work: true,
    })
    .await;
    let refused = c
        .request(ClientMsg::Checkpoint {
            parent: codex_thread.id.clone(),
            at: None,
            text: "Should be refused".into(),
            attachments: vec![],
            backend: Some("claude".into()),
            model: None,
            effort: None,
            permission_mode: None,
            ultracode: false,
        })
        .await;
    assert!(
        matches!(&refused, ServerEvent::Error { message, .. } if message.contains("isn't cleared")),
        "{refused:?}"
    );
}

/// A thread whose last reply asks something waits on the user until they
/// say it doesn't; one that answered doesn't. Both are kept.
#[tokio::test]
async fn threads_that_wait_on_the_user_are_found() {
    let mut h = Harness::with_config(|cfg| cfg.waiting_settle = Duration::ZERO).await;
    let mut c = h.client().await;
    let asks = new_root(&mut c, &h, "Soil [[reply:Which one?]]", "default").await;
    c.wait_turn(&asks).await;
    let done = new_root(&mut c, &h, "Sand [[reply:Use compost.]]", "default").await;
    c.wait_turn(&done).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while h.daemon.thread(&asks).unwrap().waiting.is_none() && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        h.daemon.thread(&asks).unwrap().waiting.as_deref(),
        Some("pick a soil")
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(h.daemon.thread(&done).unwrap().waiting, None);

    h.restart().await;
    assert_eq!(
        h.daemon.thread(&asks).unwrap().waiting.as_deref(),
        Some("pick a soil")
    );
    let mut c = h.client().await;
    c.request(ClientMsg::DismissWaiting {
        thread: asks.clone(),
    })
    .await;
    assert_eq!(h.daemon.thread(&asks).unwrap().waiting, None);
    h.restart().await;
    assert_eq!(h.daemon.thread(&asks).unwrap().waiting, None);
}

/// The navigator (docs/NAVIGATOR.md): a turn whose changes
/// block builds the graph and files a session, undo, and its own thread
/// kept out of every list.
#[tokio::test]
async fn the_navigator_keeps_a_graph_out_of_sight() {
    use proto::navigator::{NavRequest, NodeKind, NodeState};
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "Fix the Rocky PC", "default").await;
    c.wait_turn(&root).await;

    c.request(ClientMsg::WatchNavigator { on: true }).await;
    let ServerEvent::Navigator { state } = c
        .wait_for(|ev| matches!(ev, ServerEvent::Navigator { .. }))
        .await
    else {
        unreachable!()
    };
    // Everything is looked at, without choosing.
    assert_eq!((state.nodes.len(), state.changed), (0, 1));
    let block = format!(
        "{{\"nodes\": [{{\"id\": \"rocky\", \"title\": \"Rocky PC works again\", \"kind\": \"goal\", \"state\": \"active\", \"threads\": [\"{root}\", \"bogus\"]}}], \"file\": [{{\"session\": \"{root}\", \"topic\": \"Rocky PC\"}}], \"day_summary\": \"Rocky PC.\"}}"
    );
    let say = format!("Where am I? [[reply:Placed it. ```navigator {block} ```]]");
    let ack = c
        .request(ClientMsg::Navigator {
            request: NavRequest::Say { text: say },
        })
        .await;
    assert!(matches!(ack, ServerEvent::Ack { .. }), "{ack:?}");
    let ServerEvent::Navigator { state } = c
        .wait_for(|ev| {
            matches!(ev, ServerEvent::Navigator { state }
                if !state.busy && state.chat.iter().any(|m| m.from == "navigator"))
        })
        .await
    else {
        unreachable!()
    };
    assert_eq!(state.error, None);
    assert_eq!(state.nodes.len(), 1, "{:?}", state.chat);
    let n = &state.nodes[0];
    assert_eq!((n.kind, n.state), (NodeKind::Goal, NodeState::Active));
    assert_eq!(n.threads, vec![root.clone()]);
    assert_eq!(state.chat.last().unwrap().text, "Placed it.");
    assert_eq!(state.chat[0].from, "user");
    assert!(state.chat[0].text.starts_with("Where am I?"));
    assert_eq!(state.changed, 0);
    assert_eq!(state.log.len(), 1);
    assert!(state.log[0].text.contains("Rocky PC"), "{:?}", state.log);
    let filed = c.wait_thread(&root, |t| t.topic.is_some()).await;

    // Its own thread is nowhere: not sent, not in a snapshot.
    let (threads, active) = c.snapshot().await;
    assert!(threads.iter().all(|t| !t.is_navigator()));
    assert!(threads.iter().any(|t| t.id == root));
    assert!(!active.iter().any(|id| !threads.iter().any(|t| &t.id == id)));
    assert!(c.threads.values().all(|t| !t.is_navigator()));
    assert!(h.daemon.snapshot_threads().iter().any(|t| t.is_navigator()));

    c.request(ClientMsg::Navigator {
        request: NavRequest::Undo {
            entry: state.log[0].id,
        },
    })
    .await;
    c.wait_thread(&root, |t| t.topic.is_none()).await;
    assert!(filed.topic.is_some());
    let ServerEvent::Navigator { state } = c
        .wait_for(|ev| matches!(ev, ServerEvent::Navigator { state } if state.log.first().is_some_and(|e| e.undone)))
        .await
    else {
        unreachable!()
    };
    assert_eq!(state.nodes.len(), 1);
}

/// An update goes on over as many turns as it takes, and what a turn that
/// failed was told of is told again.
#[tokio::test]
async fn a_navigator_update_gets_to_every_thread() {
    use proto::navigator::{NavRequest, NavigatorState};
    async fn settled(c: &mut Client, f: impl Fn(&NavigatorState) -> bool) -> NavigatorState {
        let ServerEvent::Navigator { state } = c
            .wait_for(
                |ev| matches!(ev, ServerEvent::Navigator { state } if !state.busy && f(state)),
            )
            .await
        else {
            unreachable!()
        };
        state
    }
    let ask = |request| ClientMsg::Navigator { request };
    let h = Harness::new().await;
    let mut c = h.client().await;
    let max = burrowd::navigator::DELTA_MAX as u32;
    for i in 0..max + 2 {
        let id = new_root(&mut c, &h, &format!("Task {i}"), "default").await;
        c.wait_turn(&id).await;
    }
    c.request(ClientMsg::WatchNavigator { on: true }).await;
    settled(&mut c, |s| s.changed == max + 2).await;

    // A turn that fails: all of them are still to do.
    c.request(ask(NavRequest::Say {
        text: "Hello [[error]]".into(),
    }))
    .await;
    let s = settled(&mut c, |s| s.error.is_some()).await;
    assert_eq!(s.changed, max + 2);

    // What the user says takes one turn; an update takes the rest.
    c.request(ask(NavRequest::Update)).await;
    let s = settled(&mut c, |s| s.changed == 0).await;
    assert_eq!(s.error, None);
    let mine: Vec<&str> = s
        .chat
        .iter()
        .filter(|m| m.from == "user")
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(
        mine,
        ["Hello [[error]]", "Update (40 threads, 2 to go)", "Update"]
    );
}

#[tokio::test]
async fn backend_problem_only_blocks_that_backend() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut cfg = DaemonConfig::new(tmp.path().join("data"));
    cfg.claude.bin = PathBuf::from("/nonexistent-claude-cli");
    cfg.mirror_sessions = false;
    let daemon = Daemon::start(cfg).await.unwrap();
    let st = daemon.check_backends().await;
    assert!(!st.problems.is_empty(), "missing claude should record a problem");

    // Starting a Claude session fails with ErrorCode::Backend and the check's message.
    let err = daemon
        .new_session(
            &cwd.to_string_lossy(),
            "hello",
            &[],
            burrowd::core::NewOptions {
                backend: Some(burrow_protocol::backends::CLAUDE.into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Backend);
    assert!(
        err.message.contains("not found") || err.message.contains("nonexistent-claude-cli"),
        "unexpected message: {}",
        err.message
    );

    // On a daemon with a healthy Claude backend, a recorded problem on another
    // backend doesn't block Claude sessions.
    let h = Harness::new().await;
    h.daemon
        .set_backend_problems(burrow_protocol::backends::CODEX, vec!["codex not signed in".into()]);
    let mut c = h.client().await;
    let id = new_root(&mut c, &h, "still works on claude", "default").await;
    assert!(!c.wait_turn(&id).await);
}

#[tokio::test]
async fn navigator_settings_switch_model_and_clear_on_agent_change() {
    use proto::navigator::{BACKEND_SETTING, MODEL_SETTING, NavRequest};
    let h = Harness::new().await;
    let mut c = h.client().await;
    let root = new_root(&mut c, &h, "Fix widget", "default").await;
    c.wait_turn(&root).await;

    c.request(ClientMsg::WatchNavigator { on: true }).await;
    let ServerEvent::Navigator { state } = c
        .wait_for(|ev| matches!(ev, ServerEvent::Navigator { .. }))
        .await
    else {
        unreachable!()
    };
    assert_eq!(state.agent, "Claude Code · opus");

    // Start today's navigator session.
    c.request(ClientMsg::Navigator {
        request: NavRequest::Say {
            text: "Status? [[reply:All good.]]".into(),
        },
    })
    .await;
    c.wait_for(|ev| {
        matches!(ev, ServerEvent::Navigator { state }
            if !state.busy && state.chat.iter().any(|m| m.from == "navigator"))
    })
    .await;

    // Changing navigator_model updates the open navigator state and today's
    // thread immediately.
    c.request(ClientMsg::SetSetting {
        key: MODEL_SETTING.into(),
        value: "sonnet".into(),
    })
    .await;
    let ServerEvent::Navigator { state } = c
        .wait_for(|ev| {
            matches!(ev, ServerEvent::Navigator { state } if state.agent == "Claude Code · sonnet")
        })
        .await
    else {
        unreachable!()
    };
    assert_eq!(state.agent, "Claude Code · sonnet");
    let nav_thread = h
        .daemon
        .snapshot_threads()
        .into_iter()
        .find(|t| t.is_navigator())
        .expect("navigator thread");
    assert_eq!(nav_thread.model.as_deref(), Some("sonnet"));

    // Switching navigator_backend clears the previous backend's saved model.
    c.request(ClientMsg::SetSetting {
        key: BACKEND_SETTING.into(),
        value: "codex".into(),
    })
    .await;
    let ServerEvent::Settings { settings } = c
        .wait_for(|ev| {
            matches!(ev, ServerEvent::Settings { settings }
                if settings.iter().any(|(k, v)| k == BACKEND_SETTING && v == "codex"))
        })
        .await
    else {
        unreachable!()
    };
    assert_eq!(
        settings
            .iter()
            .find(|(k, _)| k == MODEL_SETTING)
            .map(|(_, v)| v.as_str()),
        Some("")
    );
}
