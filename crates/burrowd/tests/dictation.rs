//! Dictation end to end: a daemon pointed at a local stand-in for an
//! OpenAI-compatible `/v1/audio/transcriptions`, driven over the WebSocket.
//! No test talks to a real provider, and none reads the developer's own
//! OPENAI_API_KEY / MISTRAL_API_KEY: in-process daemons get their provider
//! explicitly, and spawned `burrowd`s run with those variables removed.

use std::collections::HashMap;
use std::io::BufRead;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use base64::Engine;
use burrow_protocol::{
    ClientEnvelope, ClientMsg, ErrorCode, MAX_AUDIO_BYTES, ServerEvent, ServerMsg, features,
    settings,
};
use burrowd::config::DictationConfig;
use burrowd::dictation::{self, Provider};
use burrowd::{Daemon, DaemonConfig};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as Ws;

const TOKEN: &str = "test-token";
const KEY: &str = "test-key";

/// Variables a spawned daemon must not inherit.
const PROVIDER_ENV: [&str; 5] = [
    "OPENAI_API_KEY",
    "MISTRAL_API_KEY",
    "BURROW_STT_URL",
    "BURROW_STT_MODEL",
    "BURROW_STT_API_KEY",
];

// ---------------------------------------------------------------- the stand-in API

/// One request as the stand-in API saw it.
#[derive(Debug, Default, Clone)]
struct Seen {
    auth: Option<String>,
    fields: HashMap<String, String>,
    file_name: String,
    file_type: String,
    file: Vec<u8>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// Starts the stand-in; returns its base URL (`http://…/v1`) and its log.
async fn stand_in_api() -> (String, Log) {
    let log = Log::default();
    let app = axum::Router::new()
        .route("/v1/audio/transcriptions", axum::routing::post(answer))
        .with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/v1"), log)
}

/// Answers like OpenAI: " hello " for a good request, its error shape for a
/// wrong key or a recording containing `[[error]]`.
async fn answer(State(log): State<Log>, headers: HeaderMap, body: Bytes) -> (StatusCode, String) {
    let header = |name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let content_type = header(CONTENT_TYPE).unwrap_or_default();
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap_or_default();
    let mut seen = Seen {
        auth: header(AUTHORIZATION),
        ..Default::default()
    };
    for (head, content) in form_parts(&body, boundary) {
        let name = attr(&head, "name").unwrap_or_default();
        if name == "file" {
            seen.file_name = attr(&head, "filename").unwrap_or_default();
            seen.file_type = head
                .lines()
                .find_map(|l| l.strip_prefix("Content-Type: "))
                .unwrap_or_default()
                .to_string();
            seen.file = content;
        } else {
            seen.fields
                .insert(name, String::from_utf8(content).unwrap_or_default());
        }
    }
    let (status, body) = if seen.auth.as_deref() != Some(&format!("Bearer {KEY}")) {
        (
            StatusCode::UNAUTHORIZED,
            r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#,
        )
    } else if find(&seen.file, b"[[error]]").is_some() {
        (
            StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"Audio file might be corrupted or unsupported"}}"#,
        )
    } else {
        (StatusCode::OK, r#"{"text":" hello "}"#)
    };
    log.lock().unwrap().push(seen);
    (status, body.to_string())
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// `(headers, content)` of each part of a `multipart/form-data` body.
fn form_parts(body: &[u8], boundary: &str) -> Vec<(String, Vec<u8>)> {
    let delim = format!("\r\n--{boundary}");
    // With a leading CRLF, every delimiter looks the same.
    let all = [b"\r\n".as_slice(), body].concat();
    let mut parts = vec![];
    let mut rest = &all[..];
    while let Some(i) = find(rest, delim.as_bytes()) {
        rest = &rest[i + delim.len()..];
        let Some(part) = rest.strip_prefix(b"\r\n") else {
            break; // "--": the end
        };
        let end = find(part, delim.as_bytes()).unwrap_or(part.len());
        let split = find(&part[..end], b"\r\n\r\n").unwrap_or(end);
        let head = String::from_utf8_lossy(&part[..split]).into_owned();
        parts.push((head, part[(split + 4).min(end)..end].to_vec()));
        rest = &part[end..];
    }
    parts
}

/// `key="value"` from a Content-Disposition header.
fn attr(head: &str, key: &str) -> Option<String> {
    let pat = format!(" {key}=\"");
    let from = head.find(&pat)? + pat.len();
    head[from..].split('"').next().map(str::to_string)
}

// ---------------------------------------------------------------- daemons and clients

struct TestDaemon {
    addr: SocketAddr,
    _tmp: tempfile::TempDir,
}

/// An in-process daemon (fake-claude, no mirroring) with this provider.
async fn start_daemon(stt: Option<Provider>) -> TestDaemon {
    let tmp = tempfile::tempdir().unwrap();
    let claude_dir = tmp.path().join("claude");
    std::fs::create_dir_all(claude_dir.join("projects")).unwrap();
    let mut cfg = DaemonConfig::new(tmp.path().join("data"));
    cfg.claude.bin = burrow_adapter::testing::fake_claude_bin();
    cfg.claude.config_dir = Some(claude_dir);
    cfg.watch_sessions = false;
    cfg.mirror_sessions = false;
    cfg.dictation = stt;
    let daemon = Daemon::start(cfg).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = burrowd::server::serve(
            daemon,
            TOKEN.into(),
            "127.0.0.1:0".parse().unwrap(),
            None,
            move |a| {
                let _ = tx.send(a);
            },
        )
        .await;
    });
    TestDaemon {
        addr: rx.await.unwrap(),
        _tmp: tmp,
    }
}

/// The provider `[dictation]` and the environment give for the stand-in.
fn configured(url: &str, key: &str) -> Provider {
    let file = DictationConfig {
        url: Some(url.into()),
        model: Some("test-model".into()),
        api_key_env: Some("STT_TEST_KEY".into()),
        ..Default::default()
    };
    let key = key.to_string();
    dictation::resolve(Some(&file), move |var| {
        (var == "STT_TEST_KEY").then(|| key.clone())
    })
    .unwrap()
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Client {
    ws: WsStream,
    next_req: u64,
    features: Vec<String>,
    seen: Vec<ServerEvent>,
}

impl Client {
    /// Connects (retrying while a spawned daemon starts) and reads the
    /// Snapshot.
    async fn connect(addr: SocketAddr) -> Client {
        let url = format!("ws://{addr}/ws?token={TOKEN}");
        let mut tries = 0;
        let ws = loop {
            match tokio_tungstenite::connect_async(&url).await {
                Ok((ws, _)) => break ws,
                Err(_) if tries < 100 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => panic!("connect to {addr}: {e}"),
            }
        };
        let mut c = Client {
            ws,
            next_req: 1,
            features: vec![],
            seen: vec![],
        };
        match c.recv().await {
            ServerEvent::Snapshot { features, .. } => c.features = features,
            other => panic!("expected the Snapshot first, got {other:?}"),
        }
        c
    }

    async fn recv(&mut self) -> ServerEvent {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(30), self.ws.next())
                .await
                .expect("timed out waiting for an event")
                .expect("socket closed")
                .unwrap();
            if let Ws::Text(t) = frame {
                let m: ServerMsg = serde_json::from_str(&t).unwrap();
                self.seen.push(m.event.clone());
                return m.event;
            }
        }
    }

    /// Sends and waits for the Transcription, Ack or Error answering it.
    async fn request(&mut self, msg: ClientMsg) -> ServerEvent {
        let req = self.next_req;
        self.next_req += 1;
        let s = serde_json::to_string(&ClientEnvelope {
            req: Some(req),
            msg,
        })
        .unwrap();
        self.ws.send(Ws::Text(s.into())).await.unwrap();
        loop {
            let ev = self.recv().await;
            match &ev {
                ServerEvent::Transcription { req: Some(r), .. }
                | ServerEvent::Ack { req: Some(r), .. }
                | ServerEvent::Error { req: Some(r), .. }
                    if *r == req =>
                {
                    return ev;
                }
                _ => {}
            }
        }
    }

    async fn transcribe(&mut self, audio: &[u8], mime: Option<&str>) -> ServerEvent {
        self.request(ClientMsg::Transcribe {
            audio: b64(audio),
            mime: mime.map(str::to_string),
        })
        .await
    }
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// The start of a WAV file, then `data`.
fn wav(data: &[u8]) -> Vec<u8> {
    [b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0".as_slice(), data].concat()
}

fn text_of(ev: ServerEvent) -> String {
    match ev {
        ServerEvent::Transcription { text, .. } => text,
        other => panic!("expected a Transcription, got {other:?}"),
    }
}

fn error_of(ev: ServerEvent) -> (ErrorCode, String) {
    match ev {
        ServerEvent::Error { code, message, .. } => (code, message),
        other => panic!("expected an Error, got {other:?}"),
    }
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn transcribes_through_the_configured_api() {
    let (url, log) = stand_in_api().await;
    let d = start_daemon(Some(configured(&url, KEY))).await;
    let mut c = Client::connect(d.addr).await;
    let mut other = Client::connect(d.addr).await;
    assert!(c.features.iter().any(|f| f == features::DICTATION));
    assert!(c.features.iter().any(|f| f == features::UPLOAD));

    let recording = wav(b"some speech");
    assert_eq!(
        text_of(c.transcribe(&recording, Some("audio/wav")).await),
        "hello"
    );
    let seen = log.lock().unwrap()[0].clone();
    assert_eq!(seen.auth.as_deref(), Some("Bearer test-key"));
    assert_eq!(seen.fields["model"], "test-model");
    assert_eq!(seen.fields["response_format"], "json");
    assert!(!seen.fields.contains_key("language"), "detected when unset");
    assert_eq!(
        (seen.file_name.as_str(), seen.file_type.as_str()),
        ("audio.wav", "audio/wav")
    );
    assert_eq!(seen.file, recording);

    // The language setting goes along; without a MIME type the bytes tell
    // the format.
    let set = ClientMsg::SetSetting {
        key: settings::DICTATION_LANGUAGE.into(),
        value: "nl".into(),
    };
    assert!(matches!(c.request(set).await, ServerEvent::Ack { .. }));
    let webm = b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81 opus";
    assert_eq!(text_of(c.transcribe(webm, None).await), "hello");
    let seen = log.lock().unwrap()[1].clone();
    assert_eq!(seen.fields["language"], "nl");
    assert_eq!(seen.file_name, "audio.webm");
    assert_eq!(seen.file, webm);

    // Bad recordings never reach the API.
    for (audio, mime) in [
        ("not base64!".to_string(), Some("audio/wav")),
        (b64(&vec![0u8; MAX_AUDIO_BYTES + 1]), Some("audio/wav")),
        (b64(b"plain text, not a recording"), None),
        (String::new(), Some("audio/wav")),
    ] {
        let ev = c
            .request(ClientMsg::Transcribe {
                audio,
                mime: mime.map(str::to_string),
            })
            .await;
        assert_eq!(error_of(ev).0, ErrorCode::BadRequest);
    }
    assert_eq!(log.lock().unwrap().len(), 2);

    // The provider's own explanation comes through.
    let (code, message) = error_of(c.transcribe(&wav(b"[[error]]"), Some("audio/wav")).await);
    assert_eq!(code, ErrorCode::Backend);
    assert!(
        message.contains("Audio file might be corrupted or unsupported"),
        "{message}"
    );

    // Only the requester hears the words.
    other
        .request(ClientMsg::CloseThread { thread: "-".into() })
        .await;
    assert!(
        !other
            .seen
            .iter()
            .any(|e| matches!(e, ServerEvent::Transcription { .. }))
    );
}

#[tokio::test]
async fn provider_failures_are_backend_errors() {
    let (url, _log) = stand_in_api().await;
    let d = start_daemon(Some(configured(&url, "wrong-key"))).await;
    let mut c = Client::connect(d.addr).await;
    let (code, message) = error_of(c.transcribe(&wav(b"hi"), Some("audio/wav")).await);
    assert_eq!(code, ErrorCode::Backend);
    assert_eq!(message, "127.0.0.1: Incorrect API key provided");

    // Nobody listening.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let d = start_daemon(Some(configured(&format!("http://{closed}/v1"), KEY))).await;
    let mut c = Client::connect(d.addr).await;
    let (code, message) = error_of(c.transcribe(&wav(b"hi"), Some("audio/wav")).await);
    assert_eq!(code, ErrorCode::Backend);
    assert!(message.starts_with("127.0.0.1: "), "{message}");
}

#[tokio::test]
async fn no_key_no_dictation() {
    let setup = dictation::resolve(None, |_| None);
    assert!(setup.is_err());
    let d = start_daemon(setup.ok()).await;
    let mut c = Client::connect(d.addr).await;
    assert!(!c.features.iter().any(|f| f == features::DICTATION));
    let (code, _) = error_of(c.transcribe(&wav(b"hi"), Some("audio/wav")).await);
    assert_eq!(code, ErrorCode::Backend);
}

// ---------------------------------------------------------------- the binary

/// `burrowd` with the given arguments and environment, but none of the
/// provider variables of whoever runs the tests.
fn burrowd(data_dir: &Path, claude_dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_burrowd"));
    cmd.arg("--data-dir").arg(data_dir).args(args);
    for var in PROVIDER_ENV.iter().chain(&["BURROW_DATA_DIR", "RUST_LOG"]) {
        cmd.env_remove(var);
    }
    cmd.env(
        "BURROW_CLAUDE_BIN",
        burrow_adapter::testing::fake_claude_bin(),
    )
    .env("CLAUDE_CONFIG_DIR", claude_dir)
    .env("NO_COLOR", "1")
    .envs(env.iter().copied());
    cmd
}

fn doctor_line(data_dir: &Path, claude_dir: &Path, env: &[(&str, &str)]) -> String {
    let out = burrowd(data_dir, claude_dir, env, &["doctor"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("secret"), "the key is never printed");
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("dictation      : "))
        .unwrap_or_else(|| panic!("no dictation line in:\n{stdout}"))
        .to_string()
}

/// Kills the spawned daemon however the test ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn doctor_and_serve_read_config_and_env() {
    let (url, log) = stand_in_api().await;
    let tmp = tempfile::tempdir().unwrap();
    let claude_dir = tmp.path().join("claude");
    std::fs::create_dir_all(claude_dir.join("projects")).unwrap();
    let empty: PathBuf = tmp.path().join("empty");

    assert_eq!(
        doctor_line(&empty, &claude_dir, &[]),
        "off (no API key: set OPENAI_API_KEY or [dictation] in config.toml)"
    );
    assert_eq!(
        doctor_line(
            &empty,
            &claude_dir,
            &[("BURROW_STT_URL", &url), ("BURROW_STT_API_KEY", "secret")]
        ),
        format!("{url} (model whisper-1, key from env BURROW_STT_API_KEY)")
    );

    // The desktop launcher's case: the key lives in config.toml.
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        data.join("config.toml"),
        format!(
            "token = \"{TOKEN}\"\nlisten = \"127.0.0.1:{port}\"\n\n[dictation]\nurl = \"{url}\"\nmodel = \"test-model\"\napi_key = \"{KEY}\"\n"
        ),
    )
    .unwrap();
    let env = [("OPENAI_API_KEY", "secret-ignored")];
    assert_eq!(
        doctor_line(&data, &claude_dir, &env),
        format!("{url} (model test-model, key from config.toml)")
    );

    let mut child = burrowd(&data, &claude_dir, &env, &["serve", "--no-mcp"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep reading the log so the daemon never blocks on it.
    let (lines_tx, lines_rx) = std::sync::mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    let _daemon = Running(child);
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            let _ = lines_tx.send(line);
        }
    });
    let mut c = Client::connect(format!("127.0.0.1:{port}").parse().unwrap()).await;
    assert!(c.features.iter().any(|f| f == features::DICTATION));
    assert_eq!(text_of(c.transcribe(&wav(b"hi"), None).await), "hello");
    assert_eq!(
        log.lock().unwrap().last().unwrap().fields["model"],
        "test-model"
    );
    // Logged once at start, without the key.
    let want = format!("dictation: {url} (model test-model, key from config.toml)");
    let mut logged = vec![];
    while let Ok(line) = lines_rx.recv_timeout(Duration::from_secs(5)) {
        assert!(!line.contains(KEY), "{line}");
        let found = line.contains(&want);
        logged.push(line);
        if found {
            return;
        }
    }
    panic!("no {want:?} in the log:\n{}", logged.join("\n"));
}
