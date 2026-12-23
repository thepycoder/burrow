//! HTTP + WebSocket front end (axum).
//!
//! * `GET /ws?token=…` — the protocol (SPEC §8). The token is required; a
//!   plain GET (no upgrade) answers 401 for a wrong one, so a client whose
//!   handshake failed can tell a refused token from a network problem.
//!   `html=1` and `z=1` are optional (see `burrow_protocol`).
//! * `GET /healthz` — liveness.
//! * everything else — the embedded phone client (`crate::web`), or the
//!   directory given with `--web-root` (e.g. the Rune wasm build) instead.

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{
    CloseFrame, Message as WsMessage, Utf8Bytes, WebSocket, WebSocketUpgrade, close_code,
};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use burrow_protocol::{
    COMPRESS_MIN_BYTES, ClientEnvelope, ClientMsg, ErrorCode, MAX_UPLOAD_BYTES, ServerEvent,
    ServerMsg, ThreadId,
};
use futures::stream::SplitSink;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::sync::{mpsc, watch};

use crate::core::{Daemon, Subscriptions};

/// Largest WebSocket message (and frame: browsers send a message as one
/// frame) a client may send: an `Upload`'s base64 data (4/3 of
/// `MAX_UPLOAD_BYTES`) plus room for the JSON around it.
const WS_MAX_MESSAGE: usize = MAX_UPLOAD_BYTES.div_ceil(3) * 4 + 4 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    daemon: Daemon,
    token: String,
    /// Turns true when the daemon shuts down: every connection then closes.
    closing: watch::Receiver<bool>,
    /// Held by every connection while it runs: [`serve_until`] waits until
    /// none does.
    alive: mpsc::Sender<()>,
}

#[derive(Deserialize)]
struct WsQuery {
    token: Option<String>,
    /// `1`: messages carry HTML from the first frame on.
    html: Option<String>,
    /// `1`: large messages are sent compressed, as binary frames.
    z: Option<String>,
    /// `work`: a work window (docs/PROFILES.md), when work windows are on.
    profile: Option<String>,
}

fn token_ok(given: Option<&str>, want: &str) -> bool {
    // Constant-time-ish compare; the token is the only auth.
    let Some(g) = given else { return false };
    g.len() == want.len()
        && g.bytes()
            .zip(want.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

fn router(state: AppState, web_root: Option<PathBuf>) -> Router {
    let r = Router::new()
        .route("/ws", get(ws_handler))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(state);
    match web_root {
        Some(dir) => r.fallback_service(tower_http::services::ServeDir::new(dir)),
        None => r.fallback(get(crate::web::asset)),
    }
}

async fn ws_handler(
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    Query(q): Query<WsQuery>,
    State(s): State<AppState>,
) -> Response {
    // The token before the upgrade, so a plain GET can check it.
    if !token_ok(q.token.as_deref(), &s.token) {
        return (StatusCode::UNAUTHORIZED, "bad or missing token").into_response();
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(not_websocket) => return not_websocket.into_response(),
    };
    let html = q.html.as_deref() == Some("1");
    let z = q.z.as_deref() == Some("1");
    let work = q.profile.as_deref() == Some("work");
    ws.max_message_size(WS_MAX_MESSAGE)
        .max_frame_size(WS_MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            let _alive = s.alive;
            connection(socket, s.daemon, s.closing, html, z, work).await
        })
}

/// A [`ServerMsg`] serialized from a borrowed event: bus messages are
/// shared by every connection, and each stamps its own `seq`.
#[derive(Serialize)]
struct Frame<'a> {
    seq: u64,
    #[serde(flatten)]
    event: &'a ServerEvent,
}

/// The sending half of a connection.
struct Out {
    tx: SplitSink<WebSocket, WsMessage>,
    /// Stamped at send time, so it is strictly increasing for every client
    /// regardless of which task produced an event.
    seq: u64,
    /// Messages carry rendered HTML (`html=1`, or `Hello { html: true }`).
    html: bool,
    /// Large messages go out compressed (`z=1`).
    z: bool,
    /// Streaming text blocks, for their HTML (only with `html`).
    live: crate::html::Live,
}

impl Out {
    /// Queues one event; [`Self::flush`] sends what is queued.
    async fn feed(&mut self, mut ev: Cow<'_, ServerEvent>) -> Result<(), axum::Error> {
        if !self.html {
            return self.send(&ev).await;
        }
        crate::html::annotate(&mut ev);
        self.send(&ev).await?;
        for extra in self.live.after(&ev) {
            self.send(&extra).await?;
        }
        Ok(())
    }

    async fn send(&mut self, ev: &ServerEvent) -> Result<(), axum::Error> {
        self.seq += 1;
        let json = match serde_json::to_string(&Frame {
            seq: self.seq,
            event: ev,
        }) {
            Ok(json) => json,
            Err(e) => {
                tracing::error!("serialize: {e}");
                return Ok(());
            }
        };
        let msg = if self.z && json.len() >= COMPRESS_MIN_BYTES {
            WsMessage::Binary(miniz_oxide::deflate::compress_to_vec(json.as_bytes(), 1).into())
        } else {
            WsMessage::Text(json.into())
        };
        self.tx.feed(msg).await
    }

    async fn flush(&mut self) -> Result<(), axum::Error> {
        self.tx.flush().await
    }
}

/// One client: what it is sent, and which transcripts it has open.
struct Conn {
    daemon: Daemon,
    out: Out,
    bus: broadcast::Receiver<Arc<ServerMsg>>,
    subs: Subscriptions,
    /// The bus position of the last resync's Snapshot: older bus messages
    /// it holds (see [`replaced_by_resync`]) are left out.
    resynced_at: u64,
    /// Each thread the last resync sent a fresh transcript of → the bus
    /// position that copy was read at. The streaming of a block (`Delta`,
    /// `MessageComplete`) from before it is left out: the copy holds the
    /// block's record, or the block goes on from the next delta. (After an
    /// `OpenThread` those go before the copy instead, see [`Conn::drain`].)
    reopened: HashMap<ThreadId, u64>,
}

/// The thread a block-streaming event (`Delta`, `MessageComplete`) is about.
fn streaming_thread(ev: &ServerEvent) -> Option<&str> {
    match ev {
        ServerEvent::Delta { thread, .. } | ServerEvent::MessageComplete { thread, .. } => {
            Some(thread)
        }
        _ => None,
    }
}

/// Whether a bus message from before a resync's Snapshot is left out after
/// it: the Snapshot holds the threads and settings it reports, and the
/// fresh transcripts that follow hold the records of the blocks it streams.
/// A block still streaming goes on from the next delta, as for a client
/// that connects mid-turn. A turn's end, a bring-back chip and errors,
/// which no Snapshot holds, are still sent.
fn replaced_by_resync(ev: &ServerEvent) -> bool {
    matches!(
        ev,
        ServerEvent::ThreadUpdated { .. }
            | ServerEvent::Settings { .. }
            | ServerEvent::AgentModels { .. }
            | ServerEvent::AgentUsage { .. }
            | ServerEvent::Delta { .. }
            | ServerEvent::MessageComplete { .. }
            | ServerEvent::ToolEvent { .. }
            | ServerEvent::PermissionRequest { .. }
    )
}

/// Whether a request's answer is left out of a resync, which sends `fresh`
/// after it: a Snapshot (`Hello`'s or `ListTrees`'), which the resync's
/// newer one replaces, or the `Transcript` (and `Streaming`) of a thread
/// `fresh` copies again (`OpenThread`'s). That copy was read before the
/// events the connection missed, which may have changed the thread; the
/// fresh one after them.
fn replaced_by_fresh(reply: &ServerEvent, fresh: &[ServerEvent]) -> bool {
    match reply {
        ServerEvent::Snapshot { .. } => true,
        ServerEvent::Transcript { thread, .. } | ServerEvent::Streaming { thread, .. } => fresh
            .iter()
            .any(|f| matches!(f, ServerEvent::Transcript { thread: t, .. } if t == thread)),
        _ => false,
    }
}

impl Conn {
    /// Queues a bus message, unless it is a transcript event this
    /// connection doesn't follow, or older than a resync that replaced it.
    async fn feed_bus(&mut self, m: &ServerMsg) -> Result<(), axum::Error> {
        let replaced = m.seq < self.resynced_at && replaced_by_resync(&m.event);
        let copied = streaming_thread(&m.event)
            .and_then(|t| self.reopened.get(t))
            .is_some_and(|&at| m.seq < at);
        if !replaced
            && !copied
            && self.subs.wants(m)
            && let Some(ev) = self.subs.shown(&m.event)
        {
            self.out.feed(ev).await
        } else {
            Ok(())
        }
    }

    /// Too slow to keep up, the connection missed events: a fresh
    /// Snapshot, then `replies` (a request's answers), then one fresh copy
    /// of each transcript it has open. An answer those replace (see
    /// [`replaced_by_fresh`]) is left out. Of the older events the bus still
    /// holds, only those these don't replace follow.
    async fn resync(&mut self, replies: Vec<ServerEvent>) -> Result<(), axum::Error> {
        // The bus is read up to its end first, before anything that waits
        // (the socket, the transcript reads): it then has room for all that
        // is emitted meanwhile, so however long those take, they can't make
        // the connection lag again. What it held that the Snapshot doesn't
        // replace is kept for after the fresh copies.
        let mut held: Vec<Arc<ServerMsg>> = Vec::new();
        let snapshot = loop {
            let at = self.daemon.bus_position();
            let snapshot = self.subs.snapshot();
            held.retain(|m| !(m.seq < at && replaced_by_resync(&m.event)));
            let mut lagged = false;
            loop {
                match self.bus.try_recv() {
                    Ok(m) if m.seq < at && replaced_by_resync(&m.event) => {}
                    Ok(m) => held.push(m),
                    // Behind again already: this Snapshot may miss what was
                    // lost, so a newer one is taken.
                    Err(TryRecvError::Lagged(_)) => lagged = true,
                    Err(_) => break,
                }
            }
            if !lagged {
                self.resynced_at = at;
                break snapshot;
            }
        };
        self.out.feed(Cow::Owned(snapshot)).await?;
        let fresh = self.subs.reopen_all().await;
        self.reopened = fresh
            .iter()
            .filter_map(|ev| match ev {
                ServerEvent::Transcript { thread, .. } => {
                    Some((thread.clone(), self.subs.since(thread)?))
                }
                _ => None,
            })
            .collect();
        for ev in replies {
            if !replaced_by_fresh(&ev, &fresh) {
                self.out.feed(Cow::Owned(ev)).await?;
            }
        }
        for ev in fresh {
            self.out.feed(Cow::Owned(ev)).await?;
        }
        for m in held {
            self.feed_bus(&m).await?;
        }
        Ok(())
    }

    /// Queues everything the bus holds now, with `replies` placed before
    /// the first message from bus position `at` on.
    async fn drain(&mut self, mut replies: Vec<ServerEvent>, at: u64) -> Result<(), axum::Error> {
        loop {
            match self.bus.try_recv() {
                Ok(m) => {
                    if m.seq >= at {
                        for ev in std::mem::take(&mut replies) {
                            self.out.feed(Cow::Owned(ev)).await?;
                        }
                    }
                    self.feed_bus(&m).await?;
                }
                Err(TryRecvError::Lagged(_)) => self.resync(std::mem::take(&mut replies)).await?,
                Err(_) => break,
            }
        }
        for ev in replies {
            self.out.feed(Cow::Owned(ev)).await?;
        }
        Ok(())
    }

    /// A message from the bus, and whatever else is ready, in one write.
    async fn forward(&mut self, first: Arc<ServerMsg>) -> Result<(), axum::Error> {
        self.feed_bus(&first).await?;
        self.drain(Vec::new(), u64::MAX).await?;
        self.out.flush().await
    }

    /// Handles a request and sends its answers after the events it caused,
    /// so an Ack never overtakes the ThreadUpdated it caused.
    async fn request(
        &mut self,
        text: Utf8Bytes,
        direct: &mpsc::UnboundedSender<ServerEvent>,
    ) -> Result<(), axum::Error> {
        // Parsed in place and freed before handling: an upload can be
        // tens of megabytes.
        let parsed = serde_json::from_str::<ClientEnvelope>(text.as_str());
        drop(text);
        // Where the answers go among the bus messages: an opened transcript
        // goes where it was read, after the transcript events it holds and
        // before those that build on it. Anything else goes last.
        let mut at = u64::MAX;
        let replies = match parsed {
            Ok(env) if is_slow(&env.msg) => {
                let (d, direct) = (self.daemon.clone(), direct.clone());
                tokio::spawn(async move {
                    // They don't open or close threads.
                    let mut none = d.subscriptions();
                    for ev in d.handle(env, &mut none).await {
                        let _ = direct.send(ev);
                    }
                });
                return Ok(());
            }
            // The Snapshot already went out with HTML on: once is enough.
            Ok(ClientEnvelope {
                req,
                msg: ClientMsg::Hello { html: true, .. },
            }) if self.out.html => vec![ServerEvent::Ack { req, thread: None }],
            Ok(env) => {
                if let ClientMsg::Hello { html: true, .. } = env.msg {
                    self.out.html = true;
                }
                let opening = match &env.msg {
                    ClientMsg::OpenThread { thread } => Some(thread.clone()),
                    _ => None,
                };
                let replies = self.daemon.handle(env, &mut self.subs).await;
                if let Some(since) = opening.and_then(|t| self.subs.since(&t)) {
                    at = since;
                }
                replies
            }
            Err(e) => vec![ServerEvent::Error {
                req: None,
                code: ErrorCode::BadRequest,
                message: format!("invalid message: {e}"),
                thread: None,
            }],
        };
        self.drain(replies, at).await?;
        self.out.flush().await
    }
}

async fn connection(
    socket: WebSocket,
    daemon: Daemon,
    mut closing: watch::Receiver<bool>,
    html: bool,
    z: bool,
    work: bool,
) {
    let (tx, mut rx) = socket.split();
    let mut conn = Conn {
        // Subscribe before the snapshot so no event falls in between.
        bus: daemon.subscribe(),
        subs: daemon.subscriptions(),
        resynced_at: 0,
        reopened: HashMap::new(),
        out: Out {
            tx,
            seq: 0,
            html,
            z,
            live: Default::default(),
        },
        daemon,
    };
    // Answers to slow requests (dictation, uploads), which run off this loop
    // so events keep flowing meanwhile.
    let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<ServerEvent>();
    conn.subs.set_window(work);
    let snapshot = Cow::Owned(conn.subs.snapshot());
    if conn.out.feed(snapshot).await.is_err() || conn.out.flush().await.is_err() {
        return;
    }
    for message in conn.daemon.problems().await {
        let ev = ServerEvent::Error {
            req: None,
            code: ErrorCode::Backend,
            message,
            thread: None,
        };
        if conn.out.feed(Cow::Owned(ev)).await.is_err() {
            return;
        }
    }
    if conn.out.flush().await.is_err() {
        return;
    }
    loop {
        let sent = tokio::select! {
            incoming = rx.next() => match incoming {
                Some(Ok(WsMessage::Text(text))) => conn.request(text, &direct_tx).await,
                Some(Ok(WsMessage::Close(_))) | None => break,
                Some(Ok(_)) => continue,
                // E.g. a message over WS_MAX_MESSAGE: the client sees the
                // connection close.
                Some(Err(e)) => {
                    tracing::debug!("websocket read: {e}");
                    break;
                }
            },
            Some(ev) = direct_rx.recv() => match conn.out.feed(Cow::Owned(ev)).await {
                Ok(()) => conn.out.flush().await,
                Err(e) => Err(e),
            },
            ev = conn.bus.recv() => match ev {
                Ok(m) => conn.forward(m).await,
                Err(RecvError::Lagged(_)) => match conn.resync(Vec::new()).await {
                    Ok(()) => conn.out.flush().await,
                    Err(e) => Err(e),
                },
                Err(RecvError::Closed) => break,
            },
            // The daemon shuts down (its only change), or its server is
            // gone: clients can tell that from a network failure.
            _ = closing.changed() => {
                let bye = CloseFrame {
                    code: close_code::AWAY,
                    reason: Utf8Bytes::from_static("burrowd is shutting down"),
                };
                let _ = conn.out.tx.send(WsMessage::Close(Some(bye))).await;
                break;
            }
        };
        if sent.is_err() {
            break;
        }
    }
}

/// Requests that may take seconds (a speech-to-text call, writing a large
/// upload, scaling a large picture down): handled in their own task, answered through the connection's
/// direct channel.
fn is_slow(msg: &ClientMsg) -> bool {
    matches!(
        msg,
        ClientMsg::Transcribe { .. } | ClientMsg::Upload { .. } | ClientMsg::GetLinkedImage { .. }
    )
}

/// Binds and serves until the future is dropped. Returns the bound address
/// through `on_bound` (useful with port 0 in tests).
pub async fn serve(
    daemon: Daemon,
    token: String,
    listen: SocketAddr,
    web_root: Option<PathBuf>,
    on_bound: impl FnOnce(SocketAddr),
) -> anyhow::Result<()> {
    let forever = std::future::pending();
    serve_until(daemon, token, listen, web_root, on_bound, forever).await
}

/// How long [`serve_until`] waits for its connections to close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// [`serve`], until `shutdown` resolves: then it stops accepting
/// connections, closes each WebSocket with a Close frame (1001, going away)
/// and returns once they are closed (or after [`CLOSE_TIMEOUT`]).
pub async fn serve_until(
    daemon: Daemon,
    token: String,
    listen: SocketAddr,
    web_root: Option<PathBuf>,
    on_bound: impl FnOnce(SocketAddr),
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    on_bound(listener.local_addr()?);
    let (close, closing) = watch::channel(false);
    let (alive, mut all_closed) = mpsc::channel(1);
    let state = AppState {
        daemon,
        token,
        closing,
        alive,
    };
    axum::serve(listener, router(state, web_root))
        .with_graceful_shutdown(async move {
            shutdown.await;
            let _ = close.send(true);
        })
        .await?;
    // Nothing is ever sent: this ends when the last connection drops its
    // sender.
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, all_closed.recv()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use burrow_protocol::{DeltaKind, ServerEvent, ServerMsg};

    #[test]
    fn token_compare() {
        assert!(super::token_ok(Some("abc"), "abc"));
        assert!(!super::token_ok(Some("abd"), "abc"));
        assert!(!super::token_ok(Some("ab"), "abc"));
        assert!(!super::token_ok(None, "abc"));
    }

    #[test]
    fn a_resync_replaces_older_snapshots_and_copies() {
        use super::replaced_by_fresh;
        let copy = |thread: &str| ServerEvent::Transcript {
            thread: thread.into(),
            messages: vec![],
        };
        let fresh = [copy("a"), copy("b")];
        assert!(replaced_by_fresh(&copy("a"), &fresh));
        assert!(!replaced_by_fresh(&copy("c"), &fresh), "not open");
        let snapshot = ServerEvent::Snapshot {
            protocol: burrow_protocol::PROTOCOL_VERSION,
            threads: vec![],
            active: vec![],
            settings: vec![],
            features: vec![],
            topics: Vec::new(),
            statuses: Vec::new(),
            agent_models: Vec::new(),
            usage: Vec::new(),
        };
        assert!(replaced_by_fresh(&snapshot, &[]));
        let ack = ServerEvent::Ack {
            req: Some(1),
            thread: None,
        };
        assert!(!replaced_by_fresh(&ack, &fresh));
    }

    #[test]
    fn frames_serialize_like_server_msgs() {
        let event = ServerEvent::Delta {
            thread: "t".into(),
            live_id: "msg_1#0".into(),
            kind: DeltaKind::Text,
            text: "he".into(),
        };
        let frame = serde_json::to_string(&super::Frame {
            seq: 4,
            event: &event,
        })
        .unwrap();
        let msg = serde_json::to_string(&ServerMsg { seq: 4, event }).unwrap();
        assert_eq!(frame, msg);
    }
}
