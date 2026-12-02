//! HTTP + WebSocket front end (axum).
//!
//! * `GET /ws?token=…` — the protocol (SPEC §8). The token is required.
//! * `GET /healthz` — liveness.
//! * everything else — the web build of the UI (`--web-root`), if configured.

use std::net::SocketAddr;
use std::path::PathBuf;

use axum::Router;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use burrow_protocol::{
    ClientEnvelope, ClientMsg, ErrorCode, MAX_UPLOAD_BYTES, ServerEvent, ServerMsg,
};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::mpsc;

use crate::core::Daemon;

/// Largest WebSocket message (and frame: browsers send a message as one
/// frame) a client may send: an `Upload`'s base64 data (4/3 of
/// `MAX_UPLOAD_BYTES`) plus room for the JSON around it.
const WS_MAX_MESSAGE: usize = MAX_UPLOAD_BYTES.div_ceil(3) * 4 + 4 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    daemon: Daemon,
    token: String,
}

#[derive(Deserialize)]
struct WsQuery {
    token: Option<String>,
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

pub fn router(daemon: Daemon, token: String, web_root: Option<PathBuf>) -> Router {
    let state = AppState { daemon, token };
    let r = Router::new()
        .route("/ws", get(ws_handler))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(state);
    match web_root {
        Some(dir) => r.fallback_service(tower_http::services::ServeDir::new(dir)),
        None => r.fallback(get(|| async {
            Html(
                "<!doctype html><title>burrowd</title><p>burrowd is running. The web UI is not built; \
                 see HANDOFF.md (<code>burrowd serve --web-root target/web</code>).</p>",
            )
        })),
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    Query(q): Query<WsQuery>,
    State(s): State<AppState>,
) -> Response {
    if !token_ok(q.token.as_deref(), &s.token) {
        return (StatusCode::UNAUTHORIZED, "bad or missing token").into_response();
    }
    ws.max_message_size(WS_MAX_MESSAGE)
        .max_frame_size(WS_MAX_MESSAGE)
        .on_upgrade(move |socket| connection(socket, s.daemon))
}

async fn connection(socket: WebSocket, daemon: Daemon) {
    let (mut tx, mut rx) = socket.split();
    // Subscribe before the snapshot so no event falls in between.
    let mut bus = daemon.subscribe();
    // `seq` is stamped per connection at send time, so it is strictly
    // increasing for every client regardless of which task produced an event.
    let mut seq: u64 = 0;
    let mut frame = |ev: ServerEvent| {
        seq += 1;
        serde_json::to_string(&ServerMsg { seq, event: ev }).map(|s| WsMessage::Text(s.into()))
    };
    // Answers to slow requests (dictation, uploads), which run off this loop
    // so events keep flowing meanwhile.
    let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<ServerEvent>();
    if let Ok(m) = frame(daemon.snapshot())
        && tx.send(m).await.is_err()
    {
        return;
    }
    for message in daemon.problems().await {
        let ev = ServerEvent::Error {
            req: None,
            code: burrow_protocol::ErrorCode::Backend,
            message,
            thread: None,
        };
        if let Ok(m) = frame(ev)
            && tx.send(m).await.is_err()
        {
            return;
        }
    }
    loop {
        tokio::select! {
            incoming = rx.next() => {
                let msg = match incoming {
                    Some(Ok(msg)) => msg,
                    // E.g. a message over WS_MAX_MESSAGE: the client sees the
                    // connection close.
                    Some(Err(e)) => {
                        tracing::debug!("websocket read: {e}");
                        break;
                    }
                    None => break,
                };
                let text = match msg {
                    WsMessage::Text(t) => t,
                    WsMessage::Close(_) => break,
                    _ => continue,
                };
                // Parsed in place and freed before handling: an upload can be
                // tens of megabytes.
                let parsed = serde_json::from_str::<ClientEnvelope>(text.as_str());
                drop(text);
                let replies = match parsed {
                    Ok(env) if is_slow(&env.msg) => {
                        let (d, direct) = (daemon.clone(), direct_tx.clone());
                        tokio::spawn(async move {
                            for ev in d.handle(env).await {
                                let _ = direct.send(ev);
                            }
                        });
                        continue;
                    }
                    Ok(env) => daemon.handle(env).await,
                    Err(e) => vec![ServerEvent::Error {
                        req: None,
                        code: ErrorCode::BadRequest,
                        message: format!("invalid message: {e}"),
                        thread: None,
                    }],
                };
                // Flush what the request broadcast first, so an Ack never
                // overtakes the ThreadUpdated it caused.
                let mut out: Vec<ServerEvent> = Vec::new();
                let mut resync = false;
                loop {
                    match bus.try_recv() {
                        Ok(m) => out.push(m.event),
                        Err(TryRecvError::Lagged(_)) => resync = true,
                        Err(_) => break,
                    }
                }
                if resync {
                    out.clear();
                    out.push(daemon.snapshot());
                }
                out.extend(replies);
                for ev in out {
                    match frame(ev) {
                        Ok(m) => if tx.send(m).await.is_err() { return },
                        Err(e) => tracing::error!("serialize: {e}"),
                    }
                }
            }
            Some(ev) = direct_rx.recv() => {
                match frame(ev) {
                    Ok(m) => if tx.send(m).await.is_err() { break },
                    Err(e) => tracing::error!("serialize: {e}"),
                }
            }
            ev = bus.recv() => {
                let ev = match ev {
                    Ok(m) => m.event,
                    // Too slow to keep up: resync with a fresh snapshot.
                    Err(RecvError::Lagged(_)) => daemon.snapshot(),
                    Err(RecvError::Closed) => break,
                };
                match frame(ev) {
                    Ok(m) => if tx.send(m).await.is_err() { break },
                    Err(e) => tracing::error!("serialize: {e}"),
                }
            }
        }
    }
}

/// Requests that may take seconds (a speech-to-text call, writing a large
/// upload): handled in their own task, answered through the connection's
/// direct channel.
fn is_slow(msg: &ClientMsg) -> bool {
    matches!(msg, ClientMsg::Transcribe { .. } | ClientMsg::Upload { .. })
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
    let listener = tokio::net::TcpListener::bind(listen).await?;
    on_bound(listener.local_addr()?);
    axum::serve(listener, router(daemon, token, web_root)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_compare() {
        assert!(super::token_ok(Some("abc"), "abc"));
        assert!(!super::token_ok(Some("abd"), "abc"));
        assert!(!super::token_ok(Some("ab"), "abc"));
        assert!(!super::token_ok(None, "abc"));
    }
}
