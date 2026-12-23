//! The embedded phone client over HTTP, and messages rendered to HTML over
//! the WebSocket for connections that ask for it.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use burrow_protocol::palette::PALETTE;
use burrow_protocol::{
    ClientEnvelope, ClientMsg, Message, MessageKind, Role, ServerEvent, ServerMsg,
};
use burrowd::{Daemon, DaemonConfig};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message as Ws;

const TOKEN: &str = "test-token";

struct Harness {
    addr: SocketAddr,
    cwd: PathBuf,
    server: tokio::task::JoinHandle<()>,
    _tmp: tempfile::TempDir,
}

impl Harness {
    /// A daemon on fake-claude, served on a free port.
    async fn start(web_root: Option<PathBuf>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("work");
        let claude_dir = tmp.path().join("claude");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(claude_dir.join("projects")).unwrap();
        let mut cfg = DaemonConfig::new(tmp.path().join("data"));
        cfg.claude.bin = burrow_adapter::testing::fake_claude_bin();
        cfg.claude.config_dir = Some(claude_dir);
        cfg.claude.extra_env = vec![("FAKE_CLAUDE_DELAY_MS".into(), "1".into())];
        cfg.mcp_command = Some(PathBuf::from(env!("CARGO_BIN_EXE_burrowd")));
        cfg.mirror_sessions = false;
        let daemon = Daemon::start(cfg).await.unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let listen = "127.0.0.1:0".parse().unwrap();
            let _ = burrowd::server::serve(daemon, TOKEN.into(), listen, web_root, move |a| {
                let _ = tx.send(a);
            })
            .await;
        });
        Harness {
            addr: rx.await.unwrap(),
            cwd,
            server,
            _tmp: tmp,
        }
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        get(self.addr, path, headers).await
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A plain HTTP/1.1 GET, without a token.
async fn get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Reply {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let reply = Reply {
        status: status.parse().unwrap(),
        headers: lines
            .map(|l| {
                let (k, v) = l.split_once(':').unwrap();
                (k.to_string(), v.trim().to_string())
            })
            .collect(),
        body: raw[split + 4..].to_vec(),
    };
    assert_eq!(reply.header("transfer-encoding"), None, "{path}");
    reply
}

#[tokio::test]
async fn serves_the_embedded_client() {
    let h = Harness::start(None).await;
    let files: [(&str, &str, &[u8]); 5] = [
        (
            "/",
            "text/html; charset=utf-8",
            include_bytes!("../web/index.html"),
        ),
        (
            "/app.js",
            "text/javascript; charset=utf-8",
            include_bytes!("../web/app.js"),
        ),
        (
            "/app.css",
            "text/css; charset=utf-8",
            include_bytes!("../web/app.css"),
        ),
        (
            "/manifest.webmanifest",
            "application/manifest+json",
            include_bytes!("../web/manifest.webmanifest"),
        ),
        (
            "/icon.svg",
            "image/svg+xml",
            include_bytes!("../web/icon.svg"),
        ),
    ];
    for (path, mime, body) in files {
        let r = h.get(path, &[]).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.header("content-type"), Some(mime), "{path}");
        assert_eq!(r.header("cache-control"), Some("no-cache"), "{path}");
        assert_eq!(r.header("content-encoding"), None, "{path}");
        assert_eq!(r.body, body, "{path}");
        let etag = r.header("etag").expect("an ETag");
        // Revalidation: unchanged, so no body.
        let again = h.get(path, &[("If-None-Match", etag)]).await;
        assert_eq!(again.status, 304, "{path}");
        assert!(again.body.is_empty(), "{path}");
        assert_eq!(again.header("etag"), Some(etag), "{path}");
        let stale = h.get(path, &[("If-None-Match", "W/\"0\"")]).await;
        assert_eq!(stale.status, 200, "{path}");
    }
    let index = h.get("/index.html", &[]).await;
    assert_eq!(index.body, include_bytes!("../web/index.html"));
    assert_eq!(h.get("/nope.js", &[]).await.status, 404);
}

#[tokio::test]
async fn palette_css_has_every_colour_and_gzips() {
    let h = Harness::start(None).await;
    let r = h.get("/palette.css", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/css; charset=utf-8"));
    let css = String::from_utf8(r.body.clone()).unwrap();
    let (dark, light) = css.split_once(":root[data-theme=\"light\"] {").unwrap();
    assert!(dark.contains(":root {"));
    for s in PALETTE {
        assert!(
            dark.contains(&format!("--c-{}: #{:06x};", s.key, s.dark)),
            "{css}"
        );
        assert!(
            light.contains(&format!("--c-{}: #{:06x};", s.key, s.light)),
            "{css}"
        );
    }
    for var in ["--c-pending:", "--c-error:"] {
        assert!(dark.contains(var) && light.contains(var), "{css}");
    }

    let gz = h
        .get("/palette.css", &[("Accept-Encoding", "gzip, br")])
        .await;
    assert_eq!(gz.header("content-encoding"), Some("gzip"));
    assert_eq!(gz.header("etag"), r.header("etag"));
    assert!(gz.body.len() < r.body.len());
    let n = gz.body.len();
    let plain = miniz_oxide::inflate::decompress_to_vec(&gz.body[10..n - 8]).unwrap();
    assert_eq!(plain, r.body);
}

#[tokio::test]
async fn web_root_overrides_the_embedded_client() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), "<p>wasm build</p>").unwrap();
    let h = Harness::start(Some(dir.path().to_path_buf())).await;
    let r = h.get("/", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body, b"<p>wasm build</p>");
    assert_eq!(h.get("/palette.css", &[]).await.status, 404);
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Client {
    ws: WsStream,
    next_req: u64,
}

impl Client {
    async fn connect(h: &Harness) -> Self {
        Self::connect_with(h, "").await
    }

    /// Connects with `query` added to the URL; the first message must be
    /// the Snapshot.
    async fn connect_with(h: &Harness, query: &str) -> Self {
        let url = format!("ws://{}/ws?token={TOKEN}{query}", h.addr);
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut c = Client { ws, next_req: 1 };
        let (first, _) = c.next().await;
        assert!(matches!(first.event, ServerEvent::Snapshot { .. }));
        c
    }

    async fn send(&mut self, msg: ClientMsg) -> u64 {
        let req = self.next_req;
        self.next_req += 1;
        let env = ClientEnvelope {
            req: Some(req),
            msg,
        };
        let text = serde_json::to_string(&env).unwrap();
        self.ws.send(Ws::Text(text.into())).await.unwrap();
        req
    }

    /// The next message, and whether it came compressed (a binary frame of
    /// raw DEFLATE).
    async fn next(&mut self) -> (ServerMsg, bool) {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(20), self.ws.next())
                .await
                .expect("timed out waiting for an event")
                .expect("socket closed")
                .unwrap();
            match frame {
                Ws::Text(t) => return (serde_json::from_str(&t).unwrap(), false),
                Ws::Binary(b) => {
                    let json = miniz_oxide::inflate::decompress_to_vec(&b).unwrap();
                    return (serde_json::from_slice(&json).unwrap(), true);
                }
                _ => {}
            }
        }
    }

    /// Reads events until `f` picks one.
    async fn until<T>(&mut self, mut f: impl FnMut(ServerEvent) -> Option<T>) -> T {
        loop {
            if let Some(v) = f(self.next().await.0.event) {
                return v;
            }
        }
    }

    /// Opens `thread` and returns its transcript.
    async fn open(&mut self, thread: &str) -> Vec<Message> {
        match self.open_frame(thread).await.0 {
            ServerEvent::Transcript { messages, .. } => messages,
            _ => unreachable!(),
        }
    }

    /// Opens `thread`: its `Transcript`, and whether it came compressed.
    async fn open_frame(&mut self, thread: &str) -> (ServerEvent, bool) {
        self.send(ClientMsg::OpenThread {
            thread: thread.into(),
        })
        .await;
        loop {
            let (m, binary) = self.next().await;
            if matches!(&m.event, ServerEvent::Transcript { thread: t, .. } if t == thread) {
                return (m.event, binary);
            }
        }
    }

    /// The next messages appended to `thread` with an assistant text
    /// containing `needle`.
    async fn appended(&mut self, thread: &str, needle: &str) -> Vec<Message> {
        self.until(|e| match e {
            ServerEvent::MessagesAppended {
                thread: t,
                messages,
            } if t == thread
                && messages.iter().any(|m| {
                    m.role == Role::Assistant
                        && m.kind == MessageKind::Text
                        && m.markdown.contains(needle)
                }) =>
            {
                Some(messages)
            }
            _ => None,
        })
        .await
    }
}

/// Text messages carry exactly `render(markdown)` when `html`; nothing else
/// ever does.
fn assert_html(msgs: &[Message], html: bool) {
    for m in msgs {
        let rendered = m.kind == MessageKind::Text && html;
        let want = rendered.then(|| burrowd::html::render(&m.markdown));
        assert_eq!(m.html, want, "{m:?}");
    }
}

#[tokio::test]
async fn html_only_for_connections_that_ask() {
    let h = Harness::start(None).await;
    let mut web = Client::connect(&h).await;
    let mut plain = Client::connect(&h).await;
    web.send(ClientMsg::Hello {
        last_seq: None,
        html: true,
    })
    .await;
    web.until(|e| matches!(e, ServerEvent::Snapshot { .. }).then_some(()))
        .await;

    let req = web
        .send(ClientMsg::NewSession {
            topic: None,
            attachments: Vec::new(),
            cwd: h.cwd.display().to_string(),
            text: "Show me *everything* [[thinking]] [[long]]".into(),
            model: None,
            effort: None,
            permission_mode: Some("auto".into()),
            ultracode: false,
            backend: None,
        })
        .await;
    let thread = web
        .until(|e| match e {
            ServerEvent::Ack {
                req: Some(r),
                thread: Some(t),
            } if r == req => Some(t),
            _ => None,
        })
        .await;
    web.until(|e| {
        matches!(e, ServerEvent::TurnComplete { thread: t, .. } if t == thread).then_some(())
    })
    .await;

    // Whole transcripts.
    let msgs = web.open(&thread).await;
    assert_html(&msgs, true);
    assert!(msgs.iter().any(|m| m.kind == MessageKind::Thinking));
    let reply = msgs
        .iter()
        .find(|m| m.markdown.contains("## Overview"))
        .and_then(|m| m.html.as_deref())
        .unwrap();
    for part in [
        "<h2>",
        "<table>",
        "<pre><code class=\"language-rust\">",
        "<blockquote>",
    ] {
        assert!(reply.contains(part), "{part} in {reply}");
    }
    let prompt = msgs.iter().find(|m| m.role == Role::User).unwrap();
    assert!(
        prompt
            .html
            .as_deref()
            .unwrap()
            .contains("<em><span data-s=\"9\">everything</span></em>")
    );

    assert_html(&plain.open(&thread).await, false);

    // Messages appended while the thread is open.
    web.send(ClientMsg::SendMessage {
        refine: false,
        attachments: Vec::new(),
        thread: thread.clone(),
        text: "Again [[reply:Second *reply* & more]]".into(),
    })
    .await;
    let msgs = web.appended(&thread, "Second").await;
    assert_html(&msgs, true);
    assert!(msgs.iter().any(|m| m.html.as_deref()
        == Some(
            "<p><span data-s=\"0\">Second </span><em><span data-s=\"8\">reply</span></em>\
             <span data-s=\"14\"> &amp; more</span></p>"
        )));
    assert_html(&plain.appended(&thread, "Second").await, false);
}

/// `html=1` turns HTML on from the first frame, so a Hello asking for it
/// only gets an Ack; `z=1` sends large messages compressed.
#[tokio::test]
async fn query_parameters_turn_on_html_and_compression() {
    let h = Harness::start(None).await;
    let mut plain = Client::connect(&h).await;
    let mut zipped = Client::connect_with(&h, "&z=1").await;
    let mut web = Client::connect_with(&h, "&html=1").await;
    // The web client still sends Hello, for older daemons.
    let req = web
        .send(ClientMsg::Hello {
            last_seq: None,
            html: true,
        })
        .await;
    web.until(|e| match e {
        ServerEvent::Snapshot { .. } => panic!("a second Snapshot"),
        ServerEvent::Ack { req: Some(r), .. } if r == req => Some(()),
        _ => None,
    })
    .await;

    // A transcript well over COMPRESS_MIN_BYTES (the prompt alone is).
    let filler = "Some context for the question. ".repeat(400);
    assert!(filler.len() > burrow_protocol::COMPRESS_MIN_BYTES);
    let req = plain
        .send(ClientMsg::NewSession {
            topic: None,
            attachments: Vec::new(),
            cwd: h.cwd.display().to_string(),
            text: format!("{filler}[[reply:A *short* answer.]]"),
            backend: None,
            model: None,
            effort: None,
            permission_mode: Some("auto".into()),
            ultracode: false,
        })
        .await;
    let thread = plain
        .until(|e| match e {
            ServerEvent::Ack {
                req: Some(r),
                thread: Some(t),
            } if r == req => Some(t),
            _ => None,
        })
        .await;
    plain
        .until(|e| {
            matches!(e, ServerEvent::TurnComplete { thread: t, .. } if t == thread).then_some(())
        })
        .await;

    // Compressed, the same message; small ones stay text.
    let (text, binary) = plain.open_frame(&thread).await;
    assert!(!binary);
    let (compressed, binary) = zipped.open_frame(&thread).await;
    assert!(binary, "a large message on a z=1 connection");
    assert_eq!(compressed, text);
    zipped
        .send(ClientMsg::CloseThread { thread: "-".into() })
        .await;
    let (ack, binary) = zipped.next().await;
    assert!(matches!(ack.event, ServerEvent::Ack { .. }) && !binary);

    // HTML from the first frame on.
    let msgs = web.open(&thread).await;
    assert!(msgs.iter().any(|m| m.markdown.contains("*short*")));
    assert_html(&msgs, true);
}

/// A client whose WebSocket handshake failed asks /ws over plain HTTP: only
/// a wrong token answers 401 (anything else is worth retrying).
#[tokio::test]
async fn a_plain_get_on_ws_tells_whether_the_token_is_wrong() {
    let h = Harness::start(None).await;
    assert_eq!(h.get("/ws?token=wrong", &[]).await.status, 401);
    assert_eq!(h.get("/ws", &[]).await.status, 401);
    let right = h.get(&format!("/ws?token={TOKEN}"), &[]).await.status;
    assert!((400..500).contains(&right) && right != 401, "{right}");
}

/// `burrowd token --host` takes a host (the listen port is added) or the
/// base URL of a proxy such as `tailscale serve` (used as is).
#[test]
fn token_links_to_a_host_or_a_proxy() {
    let data = tempfile::tempdir().unwrap();
    let link = |host: &str| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_burrowd"))
            .args(["--data-dir", &data.path().display().to_string()])
            .args(["token", "--host", host])
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = String::from_utf8(out.stdout).unwrap();
        let url = out.lines().find_map(|l| l.strip_prefix("url:")).unwrap();
        url.trim().split("?token=").next().unwrap().to_string()
    };
    assert_eq!(link("100.64.0.7"), "http://100.64.0.7:7878/");
    assert_eq!(
        link("https://box.tail1234.ts.net/"),
        "https://box.tail1234.ts.net/"
    );
}
