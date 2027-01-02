//! burrow-debug: drive burrowd from a terminal.
//!
//!   burrow-debug tree
//!   burrow-debug new ~/proj "Review this PR"         # waits, prints the reply
//!   burrow-debug show <thread>                       # transcript, highlights as [[text]]{child}
//!   burrow-debug trace <thread> <task>               # a subagent's trace (task id from `tasks`)
//!   burrow-debug fork <thread> "quoted passage" "question?"
//!   burrow-debug send <thread> "follow-up"
//!   burrow-debug ultracode <thread> on               # ultracode for its next turns
//!   burrow-debug upload ./photo.jpg                  # prints the path the daemon stored
//!   burrow-debug transcribe ./note.wav               # dictation: prints the words
//!   burrow-debug watch [<thread>...]                 # every event, one per line
//!
//! The token is read from `<data dir>/config.toml` unless `--token` is given.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use burrow_client::{Model, Requests, selection, view};
use burrow_protocol::{
    ClientMsg, MAX_AUDIO_BYTES, MAX_UPLOAD_BYTES, MessageKind, Role, ServerEvent, ServerMsg,
    features,
};
use clap::{Parser, Subcommand, ValueEnum};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as Ws;

#[derive(Parser)]
#[command(name = "burrow-debug", about = "Debug client for burrowd")]
struct Cli {
    /// Daemon address.
    #[arg(long, default_value = "127.0.0.1:7878", env = "BURROW_ADDR")]
    addr: String,
    /// Access token (default: from the daemon's config.toml).
    #[arg(long, env = "BURROW_TOKEN")]
    token: Option<String>,
    #[arg(long, env = "BURROW_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Don't wait for turns to finish.
    #[arg(long)]
    no_wait: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List trees with their branches.
    Tree,
    /// Active threads (running, needs input, done & unread).
    Active,
    /// Start a new session.
    New {
        cwd: PathBuf,
        text: String,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Run the session in ultracode (multi-agent workflow) mode.
        #[arg(long)]
        ultracode: bool,
        /// `claude`, `copilot` or `codex`; default: the daemon's `default_backend`.
        #[arg(long)]
        backend: Option<String>,
    },
    Send {
        thread: String,
        text: String,
    },
    /// Print a thread's transcript.
    Show {
        thread: String,
    },
    /// A subagent's trace (TASK is its background task's id).
    Trace {
        thread: String,
        task: String,
    },
    /// Branch from the first anchorable message containing QUOTE.
    Fork {
        thread: String,
        quote: String,
        /// Omit for "Explain this".
        question: Option<String>,
        #[arg(long)]
        message: Option<String>,
    },
    /// Checkpoint branch: fork THREAD at the end of its latest turn (or of
    /// the turn of --message) without highlighting anything.
    Checkpoint {
        thread: String,
        question: String,
        #[arg(long)]
        message: Option<String>,
    },
    /// Edit prompt --message (a uuid prefix) of THREAD in place: the thread
    /// is rewound to just before it and TEXT sent instead.
    Edit {
        thread: String,
        text: String,
        #[arg(long)]
        message: String,
    },
    Interrupt {
        thread: String,
    },
    /// Stop one running background task (TASK is its id), the turn and
    /// other tasks running on.
    StopTask {
        thread: String,
        task: String,
    },
    /// Answer the pending permission request.
    Allow {
        thread: String,
    },
    Deny {
        thread: String,
        #[arg(default_value = "Denied from burrow-debug")]
        message: String,
    },
    /// Mark a branch for its parent (asks for its conclusion if it has none).
    Mark {
        thread: String,
        #[arg(long)]
        off: bool,
    },
    /// Ask a branch for its conclusion.
    Conclude {
        thread: String,
    },
    Read {
        thread: String,
    },
    Reroll {
        thread: String,
    },
    /// Turn ultracode on or off for a thread's next turns.
    Ultracode {
        thread: String,
        state: Switch,
    },
    /// Upload a file to the daemon; prints where it was stored.
    Upload {
        file: PathBuf,
    },
    /// Transcribe a recording with the daemon's dictation; prints the words,
    /// and how long it took on stderr.
    Transcribe {
        file: PathBuf,
        /// MIME type, e.g. audio/webm (default: the daemon reads the bytes).
        #[arg(long)]
        mime: Option<String>,
    },
    Importable,
    Import {
        session_id: String,
        /// `claude`, `copilot` or `codex`.
        #[arg(long, default_value = "claude")]
        backend: String,
    },
    Settings,
    Set {
        key: String,
        value: String,
    },
    /// Print every event. Transcript events (`transcript`,
    /// `messages_appended`, `transcript_tail`) only come for the THREADs
    /// given, which are opened first.
    Watch {
        #[arg(value_name = "THREAD")]
        threads: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Switch {
    On,
    Off,
}

struct Conn {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    model: Model,
    reqs: Requests,
    echo: bool,
}

impl Conn {
    async fn next(&mut self) -> Result<ServerEvent> {
        loop {
            let frame = self.ws.next().await.context("connection closed")??;
            if let Ws::Text(t) = frame {
                let m: ServerMsg = serde_json::from_str(&t)?;
                if self.echo {
                    println!("{t}");
                }
                self.model.apply(&m);
                return Ok(m.event);
            }
        }
    }

    async fn send(&mut self, msg: ClientMsg) -> Result<u64> {
        let (req, s) = self.reqs.json(msg);
        self.ws.send(Ws::Text(s.into())).await?;
        Ok(req)
    }

    /// Sends and waits for Ack (returns the created thread, if any).
    async fn request(&mut self, msg: ClientMsg) -> Result<Option<String>> {
        match self.call(msg).await? {
            ServerEvent::Ack { thread, .. } => Ok(thread),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    /// Sends and waits for the event that answers it (an Error fails).
    async fn call(&mut self, msg: ClientMsg) -> Result<ServerEvent> {
        let req = self.send(msg).await?;
        loop {
            match self.next().await? {
                ServerEvent::Error {
                    req: Some(r),
                    code,
                    message,
                    thread,
                } if r == req => {
                    bail!(
                        "{code:?}: {message}{}",
                        thread.map(|t| format!(" (thread {t})")).unwrap_or_default()
                    )
                }
                ev @ (ServerEvent::Ack { req: Some(r), .. }
                | ServerEvent::Uploaded { req: Some(r), .. }
                | ServerEvent::Transcription { req: Some(r), .. })
                    if r == req =>
                {
                    return Ok(ev);
                }
                _ => {}
            }
        }
    }

    async fn open(&mut self, thread: &str) -> Result<()> {
        self.send(ClientMsg::OpenThread {
            thread: thread.into(),
        })
        .await?;
        while !self.model.transcript(thread).is_some_and(|t| t.loaded) {
            self.next().await?;
        }
        Ok(())
    }

    /// Streams deltas of `thread` to stdout until its turn completes.
    async fn follow(&mut self, thread: &str) -> Result<()> {
        loop {
            match self.next().await? {
                ServerEvent::Delta {
                    thread: t, text, ..
                } if t == thread => {
                    use std::io::Write;
                    print!("{text}");
                    std::io::stdout().flush().ok();
                }
                ServerEvent::PermissionRequest { thread: t, request } if t == thread => {
                    println!(
                        "\n[needs input] {} — answer with: burrow-debug allow|deny {thread}",
                        request.summary
                    );
                    return Ok(());
                }
                ServerEvent::TurnComplete {
                    thread: t,
                    is_error,
                } if t == thread => {
                    println!();
                    if is_error {
                        let err = self
                            .model
                            .thread(thread)
                            .and_then(|t| t.error.clone())
                            .unwrap_or_default();
                        println!("[turn failed] {err}");
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
    }
}

fn token_from_config(data_dir: Option<PathBuf>) -> Result<String> {
    let dir = data_dir.unwrap_or_else(|| {
        dirs::data_dir()
            .unwrap_or_else(|| ".".into())
            .join("burrow")
    });
    let raw = std::fs::read_to_string(dir.join("config.toml")).with_context(|| {
        format!(
            "no token given and {} is unreadable",
            dir.join("config.toml").display()
        )
    })?;
    let v: toml::Value = toml::from_str(&raw)?;
    Ok(v.get("token")
        .and_then(|t| t.as_str())
        .context("config.toml has no token")?
        .to_string())
}

fn print_tree(model: &Model) {
    fn walk(n: &view::TreeNode, depth: usize) {
        let t = &n.thread;
        let label = view::label(t, 8);
        let flags = format!(
            "{}{}{}",
            t.state.as_str(),
            if t.unread { ", unread" } else { "" },
            t.color
                .as_ref()
                .map(|c| format!(", {c}"))
                .unwrap_or_default()
        );
        println!("{}{}  {}  [{flags}]", "  ".repeat(depth), t.id, label);
        for c in &n.children {
            walk(c, depth + 1);
        }
    }
    for n in view::trees(model) {
        walk(&n, 0);
    }
}

fn print_transcript(model: &Model, thread: &str) {
    let Some(tr) = model.transcript(thread) else {
        return;
    };
    match model.thread(thread).and_then(|t| t.anchor.clone()) {
        Some(a) if a.checkpoint => println!("── checkpoint branch of {}\n", a.parent_id),
        Some(a) => println!(
            "── branch of {} from: \u{201c}{}\u{201d}\n",
            a.parent_id, a.quote
        ),
        None => {}
    }
    let hl = view::highlights(model, thread);
    for m in tr.messages() {
        let mut text = m.markdown.clone();
        if let Some(spans) = hl.get(&m.uuid) {
            for s in spans.iter().rev() {
                if s.end <= text.len() {
                    text.insert_str(s.end, &format!("]]{{{}}}", s.child_id));
                    text.insert_str(s.start, "[[");
                }
            }
        }
        let who = match (&m.role, &m.kind) {
            (Role::User, MessageKind::Text) => "user",
            (Role::Assistant, MessageKind::Text) => "assistant",
            (_, MessageKind::Thinking) => "thinking",
            (_, MessageKind::ToolUse { .. }) => "tool",
            (_, MessageKind::ToolResult { .. }) => "result",
            _ => "notice",
        };
        println!("[{who} {}]\n{text}\n", &m.uuid[..8.min(m.uuid.len())]);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let token = match cli.token {
        Some(t) => t,
        None => token_from_config(cli.data_dir.clone())?,
    };
    let url = format!("ws://{}/ws?token={token}", cli.addr);
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .with_context(|| format!("connect to {}", cli.addr))?;
    let echo = matches!(cli.cmd, Cmd::Watch { .. });
    let mut c = Conn {
        ws,
        model: Model::new(),
        reqs: Requests::default(),
        echo,
    };
    c.next().await?; // Snapshot
    let wait = !cli.no_wait;

    match cli.cmd {
        Cmd::Tree => print_tree(&c.model),
        Cmd::Active => {
            for r in view::active_rows(&c.model) {
                println!(
                    "{}  {:?}  {}  ({})",
                    r.thread_id, r.swatch, r.label, r.tree_title
                );
            }
            println!("{}", view::window_title(&c.model));
        }
        Cmd::New {
            cwd,
            text,
            mode,
            model,
            ultracode,
            backend,
        } => {
            let cwd = std::fs::canonicalize(&cwd)?;
            let id = c
                .request(ClientMsg::NewSession {
                    topic: None,
                    attachments: Vec::new(),
                    cwd: cwd.display().to_string(),
                    text,
                    model,
                    effort: None,
                    permission_mode: mode,
                    ultracode,
                    backend,
                })
                .await?
                .context("no thread id")?;
            println!("thread {id}");
            if wait {
                c.follow(&id).await?;
            }
        }
        Cmd::Send { thread, text } => {
            c.request(ClientMsg::SendMessage {
                refine: false,
                attachments: Vec::new(),
                thread: thread.clone(),
                text,
            })
            .await?;
            if wait {
                c.follow(&thread).await?;
            }
        }
        Cmd::Show { thread } => {
            c.open(&thread).await?;
            print_transcript(&c.model, &thread);
        }
        Cmd::Trace { thread, task } => {
            c.send(ClientMsg::ReadTrace {
                thread: thread.clone(),
                task: task.clone(),
                from: 0,
            })
            .await?;
            while c.model.trace(&thread, &task).is_none() {
                if let ServerEvent::Error { message, .. } = c.next().await? {
                    bail!("{message}");
                }
            }
            print_transcript(&c.model, &burrow_client::trace_key(&thread, &task));
        }
        Cmd::Fork {
            thread,
            quote,
            question,
            message,
        } => {
            c.open(&thread).await?;
            let tr = c.model.transcript(&thread).cloned().unwrap_or_default();
            let (uuid, start) = tr
                .messages()
                .iter()
                .filter(|m| {
                    m.is_anchorable()
                        && message
                            .as_ref()
                            .is_none_or(|u| m.uuid.starts_with(u.as_str()))
                })
                .find_map(|m| m.markdown.find(&quote).map(|s| (m.uuid.clone(), s)))
                .context("quote not found in an anchorable message")?;
            let sel = selection::check(&c.model, &thread, &uuid, start, start + quote.len())
                .map_err(|e| anyhow::anyhow!("{e:?}: {}", e.explain()))?;
            let req = selection::fork_request(&c.model, &sel, question.as_deref());
            let child = c.request(req).await?.context("no thread id")?;
            println!("branch {child}");
            if wait {
                c.follow(&child).await?;
            }
        }
        Cmd::Checkpoint {
            thread,
            question,
            message,
        } => {
            c.open(&thread).await?;
            let at = match message {
                Some(prefix) => Some(
                    c.model
                        .transcript(&thread)
                        .and_then(|t| t.messages().iter().find(|m| m.uuid.starts_with(&prefix)))
                        .map(|m| m.uuid.clone())
                        .context("no message with that uuid prefix")?,
                ),
                None => None,
            };
            let child = c
                .request(ClientMsg::Checkpoint {
                    attachments: Vec::new(),
                    parent: thread,
                    at,
                    text: question,
                    backend: None,
                    model: None,
                    effort: None,
                    permission_mode: None,
                    ultracode: false,
                })
                .await?
                .context("no thread id")?;
            println!("checkpoint {child}");
            if wait {
                c.follow(&child).await?;
            }
        }
        Cmd::Edit {
            thread,
            text,
            message,
        } => {
            c.open(&thread).await?;
            let message = c
                .model
                .transcript(&thread)
                .and_then(|t| t.messages().iter().find(|m| m.uuid.starts_with(&message)))
                .map(|m| m.uuid.clone())
                .context("no message with that uuid prefix")?;
            c.request(ClientMsg::EditMessage {
                thread: thread.clone(),
                message,
                text,
            })
            .await?;
            if wait {
                c.follow(&thread).await?;
            }
        }
        Cmd::Interrupt { thread } => {
            c.request(ClientMsg::Interrupt { thread }).await?;
        }
        Cmd::StopTask { thread, task } => {
            c.request(ClientMsg::StopTask { thread, task }).await?;
        }
        Cmd::Allow { thread } | Cmd::Deny { thread, .. }
            if c.model
                .thread(&thread)
                .and_then(|t| t.pending.clone())
                .is_none() =>
        {
            bail!("thread {thread} has no pending request")
        }
        Cmd::Allow { thread } => {
            let p = c
                .model
                .thread(&thread)
                .and_then(|t| t.pending.clone())
                .unwrap();
            c.request(ClientMsg::AnswerPermission {
                thread: thread.clone(),
                req_id: p.id,
                allow: true,
                updated_input: None,
                message: None,
            })
            .await?;
            if wait {
                c.follow(&thread).await?;
            }
        }
        Cmd::Deny { thread, message } => {
            let p = c
                .model
                .thread(&thread)
                .and_then(|t| t.pending.clone())
                .unwrap();
            c.request(ClientMsg::AnswerPermission {
                thread: thread.clone(),
                req_id: p.id,
                allow: false,
                updated_input: None,
                message: Some(message),
            })
            .await?;
            if wait {
                c.follow(&thread).await?;
            }
        }
        Cmd::Mark { thread, off } => {
            c.request(ClientMsg::SetMarked { thread, on: !off }).await?;
        }
        Cmd::Conclude { thread } => {
            c.request(ClientMsg::Conclude { thread }).await?;
        }
        Cmd::Read { thread } => {
            c.request(ClientMsg::MarkRead { thread }).await?;
        }
        Cmd::Reroll { thread } => {
            c.request(ClientMsg::RerollColor {
                thread: thread.clone(),
            })
            .await?;
            println!(
                "{:?}",
                c.model.thread(&thread).and_then(|t| t.color.clone())
            );
        }
        Cmd::Ultracode { thread, state } => {
            c.request(ClientMsg::SetUltracode {
                thread,
                on: matches!(state, Switch::On),
            })
            .await?;
        }
        Cmd::Upload { file } => {
            let bytes = std::fs::read(&file).with_context(|| format!("read {}", file.display()))?;
            // Checked here: the daemon closes a connection whose message is
            // too large, without an answer.
            if bytes.len() > MAX_UPLOAD_BYTES {
                bail!(
                    "{} is larger than the {} MiB the daemon accepts",
                    file.display(),
                    MAX_UPLOAD_BYTES / (1024 * 1024)
                );
            }
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            match c.call(ClientMsg::Upload { name, data }).await? {
                ServerEvent::Uploaded { path, .. } => println!("{path}"),
                other => bail!("unexpected answer: {other:?}"),
            }
        }
        Cmd::Transcribe { file, mime } => {
            if !c.model.has_feature(features::DICTATION) {
                bail!("dictation is off on this daemon (see `burrowd doctor`)");
            }
            let bytes = std::fs::read(&file).with_context(|| format!("read {}", file.display()))?;
            if bytes.len() > MAX_AUDIO_BYTES {
                bail!(
                    "{} is larger than the {} MiB the daemon accepts",
                    file.display(),
                    MAX_AUDIO_BYTES / (1024 * 1024)
                );
            }
            let audio = base64::engine::general_purpose::STANDARD.encode(bytes);
            let started = std::time::Instant::now();
            match c.call(ClientMsg::Transcribe { audio, mime }).await? {
                ServerEvent::Transcription { text, .. } => {
                    println!("{text}");
                    eprintln!("({:.2} s)", started.elapsed().as_secs_f64());
                }
                other => bail!("unexpected answer: {other:?}"),
            }
        }
        Cmd::Importable => {
            c.send(ClientMsg::ListImportable).await?;
            while c.model.importable.is_none() {
                c.next().await?;
            }
            for p in c.model.importable.clone().unwrap() {
                println!("{}", p.cwd);
                for s in p.sessions {
                    let mark = if s.thread_id.is_some() {
                        " (in burrow)"
                    } else {
                        ""
                    };
                    println!(
                        "  {}  [{}]  {} msgs  {}{mark}",
                        s.session_id, s.backend, s.message_count, s.title
                    );
                }
            }
        }
        Cmd::Import {
            session_id,
            backend,
        } => {
            let id = c
                .request(ClientMsg::Import {
                    backend,
                    session_id,
                })
                .await?;
            println!("thread {}", id.unwrap_or_default());
        }
        Cmd::Settings => {
            for (k, v) in &c.model.settings {
                println!("{k} = {v}");
            }
        }
        Cmd::Set { key, value } => {
            c.request(ClientMsg::SetSetting { key, value }).await?;
        }
        Cmd::Watch { threads } => {
            for thread in threads {
                c.send(ClientMsg::OpenThread { thread }).await?;
            }
            loop {
                c.next().await?;
            }
        }
    }
    // Give the daemon a moment to flush before we hang up.
    let _ = tokio::time::timeout(Duration::from_millis(50), c.ws.close(None)).await;
    Ok(())
}
