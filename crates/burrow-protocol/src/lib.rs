//! Wire protocol between `burrowd` and its clients (SPEC §8).
//!
//! Transport: WebSocket, one JSON object per text frame.
//! * Client → daemon: [`ClientMsg`], optionally tagged with a `req` id that the
//!   daemon echoes in [`ServerEvent::Ack`] / [`ServerEvent::Error`].
//! * Daemon → client: [`ServerMsg`] = `{ "seq": n, ...ServerEvent }`. `seq` is
//!   strictly increasing per connection, starting at 1 with the Snapshot. On
//!   (re)connect the daemon always starts with a fresh [`ServerEvent::Snapshot`];
//!   there is no replay log. Events a request causes are delivered before its
//!   `Ack`.
//!
//! This crate is dependency-light (serde only) so it compiles for wasm.

pub mod palette;

use serde::{Deserialize, Serialize};

/// Bumped on any breaking change to these types. Sent in `Snapshot`.
pub const PROTOCOL_VERSION: u32 = 1;

pub type ThreadId = String;
pub type SessionId = String;
/// uuid of a JSONL record in the backend's session store.
pub type RecordUuid = String;

// ---------------------------------------------------------------- threads

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadState {
    /// No turn running. The backing process may or may not be alive.
    Idle,
    /// A turn is running, or a fork is waiting for its parent's turn to end.
    Running,
    /// Waiting on the user: a permission request or a question.
    NeedsInput,
    /// The last turn failed (process crash, API error, bad fork point...).
    Error,
}

impl ThreadState {
    pub fn as_str(self) -> &'static str {
        match self {
            ThreadState::Idle => "idle",
            ThreadState::Running => "running",
            ThreadState::NeedsInput => "needs_input",
            ThreadState::Error => "error",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "idle" => ThreadState::Idle,
            "running" => ThreadState::Running,
            "needs_input" => ThreadState::NeedsInput,
            "error" => ThreadState::Error,
            _ => return None,
        })
    }
    /// Running or needs input: something is in flight.
    pub fn is_busy(self) -> bool {
        matches!(self, ThreadState::Running | ThreadState::NeedsInput)
    }
}

/// The highlight in a parent message that spawned a child thread (SPEC §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub parent_id: ThreadId,
    /// Record holding the highlighted passage. Offsets index into that
    /// record's `Message::markdown` exactly as the daemon sent it.
    pub message_uuid: RecordUuid,
    /// Record the fork resumes at (last indexable record of that turn).
    /// `None` while the fork waits for the parent's turn to finish.
    pub fork_at_uuid: Option<RecordUuid>,
    /// Byte offsets, `[start, end)`, into the message's markdown source.
    pub start: usize,
    pub end: usize,
    pub quote: String,
    pub prefix: String,
    pub suffix: String,
    /// A checkpoint branch: forked at the end of a turn without a passage
    /// (`start == end == 0`, empty `quote`). `message_uuid` is a text record
    /// of that turn. Several checkpoints may share one fork point, and they
    /// never overlap passages.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checkpoint: bool,
}

impl Anchor {
    pub fn overlaps(&self, message_uuid: &str, start: usize, end: usize) -> bool {
        !self.checkpoint
            && self.message_uuid == message_uuid
            && start < self.end
            && self.start < end
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub id: ThreadId,
    /// `"claude"` (v1), `"codex"` (v2) ...
    pub backend: String,
    /// Backend session id. Empty until the backend has assigned one.
    pub session_id: SessionId,
    pub cwd: String,
    /// Id of the root thread of this tree (equal to `id` for roots).
    pub tree_id: ThreadId,
    pub parent_id: Option<ThreadId>,
    pub title: Option<String>,
    /// Palette key (see [`palette`]); `None` until the thread first finishes.
    pub color: Option<String>,
    pub state: ThreadState,
    /// Finished (or failed) since the user last opened it.
    pub unread: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    /// Opened from an existing Claude Code session rather than started here.
    pub imported: bool,
    /// Unix milliseconds.
    pub created_at: i64,
    pub updated_at: i64,
    /// Set for every non-root thread.
    pub anchor: Option<Anchor>,
    /// For forks: the user's question (first prompt minus the quote).
    pub question: Option<String>,
    /// First line of the latest assistant text, for right-bar cards.
    pub last_answer_line: Option<String>,
    /// Outstanding permission request / question, if `state == NeedsInput`.
    pub pending: Option<PermissionRequest>,
    /// Human-readable reason when `state == Error`.
    pub error: Option<String>,
    /// Ultracode (Claude Code's standing multi-agent workflow mode) for this
    /// thread's turns. Branches started from it inherit it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ultracode: bool,
}

impl Thread {
    pub fn is_root(&self) -> bool {
        self.parent_id.is_none()
    }
    /// Shown in the left bar's Active section (SPEC §6.5).
    pub fn is_active(&self) -> bool {
        self.state.is_busy() || self.unread
    }
    pub fn is_done_unread(&self) -> bool {
        self.unread && self.state == ThreadState::Idle
    }
}

// ---------------------------------------------------------------- transcript

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageKind {
    /// Markdown text: an assistant text block or a user prompt.
    Text,
    Thinking,
    /// `markdown` holds a one-line summary, e.g. "Bash: ls -la".
    ToolUse {
        tool_use_id: String,
        name: String,
    },
    /// `markdown` holds a truncated preview of the output.
    ToolResult {
        tool_use_id: String,
        is_error: bool,
    },
    /// Compact boundary, interruption, slash-command output, etc.
    Notice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unanchorable {
    /// Before the session's last `/compact`: Claude Code cannot resume there.
    PreCompact,
    /// Delivered mid-turn; not a record the resume loader indexes.
    MidTurn,
    /// Tool plumbing, thinking, notices.
    NotText,
}

/// One displayable unit. Claude Code writes one JSONL record per content
/// block, so an assistant reply with thinking + text + tool call is three
/// `Message`s sharing `api_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub uuid: RecordUuid,
    pub role: Role,
    #[serde(flatten)]
    pub kind: MessageKind,
    /// The text the UI renders. Anchor offsets index into this exact string.
    pub markdown: String,
    /// 0-based index of the user turn this belongs to (within the thread view).
    pub turn: u32,
    /// API message id (`msg_...`) and content-block index, for matching a
    /// streamed live block to its final record.
    pub api_id: Option<String>,
    pub block_index: Option<u32>,
    /// `None` means a Branch may start here.
    pub unanchorable: Option<Unanchorable>,
    /// Unix milliseconds.
    pub timestamp: Option<i64>,
    /// For a fork's first user message: the anchor quote was stripped from
    /// `markdown` (the UI pins the quote above the conversation instead).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_fork_prompt: bool,
    /// `markdown` rendered to HTML, for text messages on connections that
    /// asked for it in [`ClientMsg::Hello`] (the web client); `None`
    /// otherwise. Every text run
    /// carries its source byte offsets (see `burrowd::html`), so a DOM
    /// selection maps back to `markdown` offsets exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
}

impl Message {
    pub fn is_anchorable(&self) -> bool {
        self.unanchorable.is_none()
    }
}

/// Identifies a block that is still streaming: `"<api_id>#<block_index>"`.
pub fn live_id(api_id: &str, block_index: u32) -> String {
    format!("{api_id}#{block_index}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    Text,
    Thinking,
}

// ---------------------------------------------------------------- permissions

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    /// Opaque id; echo it in `AnswerPermission`.
    pub id: String,
    pub tool: String,
    /// Tool input as sent by the backend (e.g. `{"command": "ls"}`).
    pub input: serde_json::Value,
    /// Short human summary, e.g. "Bash: ls -la".
    pub summary: String,
    /// `AskUserQuestion` and friends: the UI should render a question form,
    /// and answer with `updated_input`.
    #[serde(default)]
    pub is_question: bool,
}

// ---------------------------------------------------------------- import

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportableSession {
    pub backend: String,
    pub session_id: SessionId,
    pub cwd: String,
    pub title: String,
    /// Unix milliseconds of the newest record.
    pub updated_at: i64,
    pub message_count: u32,
    /// Already a Burrow thread (native or imported)?
    pub thread_id: Option<ThreadId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportableProject {
    pub cwd: String,
    pub updated_at: i64,
    pub sessions: Vec<ImportableSession>,
}

// ---------------------------------------------------------------- bring back

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BringBackChip {
    pub child_id: ThreadId,
    pub color: Option<String>,
    /// A few words of the anchor quote.
    pub quote_excerpt: String,
    pub summary: String,
}

impl BringBackChip {
    /// Plain-text form the composer can fall back to.
    pub fn to_text(&self) -> String {
        format!(
            "From \u{201c}{}\u{201d}: {}",
            self.quote_excerpt, self.summary
        )
    }
}

// ---------------------------------------------------------------- features

pub mod features {
    //! Optional capabilities the daemon lists in `Snapshot::features`.
    /// Speech to text is configured: offer a dictation button.
    pub const DICTATION: &str = "dictation";
    /// The daemon accepts `Upload`.
    pub const UPLOAD: &str = "upload";
}

// ---------------------------------------------------------------- settings

pub mod settings {
    //! Setting keys (SPEC §7). Values are strings on the wire.
    pub const RETURN_TO_PARENT: &str = "return_to_parent"; // "true" | "false"
    pub const CHILD_LAYOUT: &str = "child_layout"; // "split" | "full"
    pub const SOUND: &str = "sound"; // "true" | "false"
    pub const DEFAULT_PERMISSION_MODE: &str = "default_permission_mode"; // "inherit" | mode
    pub const IDLE_TIMEOUT_SECS: &str = "idle_timeout_secs"; // integer
    pub const THEME: &str = "theme"; // "dark" | "light" | "system"
    pub const DEFAULT_MODEL: &str = "default_model"; // "" = claude's default
    pub const DEFAULT_EFFORT: &str = "default_effort"; // "" = claude's default
    /// Font for Claude's replies in the UI.
    pub const REPLY_FONT: &str = "reply_font"; // "sans" | "serif"
    /// Interface font.
    pub const UI_FONT: &str = "ui_font"; // "noto" | "inter"
    /// Show every Claude Code session as a tree and keep them in sync.
    pub const MIRROR_SESSIONS: &str = "mirror_sessions"; // "true" | "false"
    /// Language spoken when dictating: an ISO-639-1 code, "" = detect.
    pub const DICTATION_LANGUAGE: &str = "dictation_language";

    pub fn defaults() -> Vec<(&'static str, &'static str)> {
        vec![
            (RETURN_TO_PARENT, "true"),
            (CHILD_LAYOUT, "split"),
            (SOUND, "true"),
            (DEFAULT_PERMISSION_MODE, "inherit"),
            (IDLE_TIMEOUT_SECS, "300"),
            (THEME, "dark"),
            (DEFAULT_MODEL, ""),
            (DEFAULT_EFFORT, ""),
            (MIRROR_SESSIONS, "true"),
            (REPLY_FONT, "sans"),
            (UI_FONT, "noto"),
            (DICTATION_LANGUAGE, ""),
        ]
    }
}

/// The "Explain this" button's fixed question (SPEC §5.4).
pub const EXPLAIN_THIS: &str =
    "Explain this passage in more depth, in the context of the conversation so far.";

/// Formats a fork's first message: the quote as a Markdown blockquote, then
/// the question (SPEC §5.4).
pub fn fork_prompt(quote: &str, question: &str) -> String {
    let quoted: Vec<String> = quote
        .lines()
        .map(|l| {
            if l.is_empty() {
                ">".to_string()
            } else {
                format!("> {l}")
            }
        })
        .collect();
    format!("{}\n\n{}", quoted.join("\n"), question)
}

/// Inverse of [`fork_prompt`]: if `text` starts with exactly the blockquote
/// of `quote`, returns the question part.
pub fn strip_fork_prompt<'a>(text: &'a str, quote: &str) -> Option<&'a str> {
    let head = fork_prompt(quote, "");
    text.strip_prefix(head.as_str())
}

// ---------------------------------------------------------------- client → daemon

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientEnvelope {
    /// Optional request id, echoed in `Ack` / `Error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<u64>,
    #[serde(flatten)]
    pub msg: ClientMsg,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Optional first message. `last_seq` is informational in v1 (the daemon
    /// always answers with a fresh Snapshot).
    Hello {
        last_seq: Option<u64>,
        /// Send [`Message::html`] with every text message on this connection.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        html: bool,
    },
    /// Re-send the Snapshot.
    ListTrees,
    /// Subscribe to a thread's transcript; answered with `Transcript`.
    OpenThread {
        thread: ThreadId,
    },
    /// Stop streaming transcript updates for a thread.
    CloseThread {
        thread: ThreadId,
    },
    /// Start a new root session in `cwd` and send `text` as its first message.
    NewSession {
        cwd: String,
        text: String,
        /// Missing: the `default_model` setting; empty: Claude Code's own
        /// default, whatever the setting says.
        #[serde(default)]
        model: Option<String>,
        /// Like `model`, with the `default_effort` setting.
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        permission_mode: Option<String>,
        /// Run the session in ultracode (see [`ClientMsg::SetUltracode`]).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ultracode: bool,
    },
    SendMessage {
        thread: ThreadId,
        text: String,
    },
    Interrupt {
        thread: ThreadId,
    },
    /// Branch from a passage (SPEC §6.2). `start`/`end` are byte offsets into
    /// the `markdown` of message `message_uuid` in `parent`'s transcript.
    /// The daemon recomputes `quote`/`prefix`/`suffix` from its own copy and
    /// rejects the fork if `quote` does not match.
    Fork {
        parent: ThreadId,
        message_uuid: RecordUuid,
        start: usize,
        end: usize,
        quote: String,
        #[serde(default)]
        prefix: String,
        #[serde(default)]
        suffix: String,
        /// The question. Use [`EXPLAIN_THIS`] for "Explain this".
        text: String,
    },
    /// Checkpoint branch: fork `parent` at the end of a turn without
    /// highlighting anything, leaving the parent as it is. `at` is any text
    /// message of that turn; `None` means the latest turn (if it is still
    /// running, the fork starts when it ends). `text` is the first message.
    Checkpoint {
        parent: ThreadId,
        #[serde(default)]
        at: Option<RecordUuid>,
        text: String,
    },
    AnswerPermission {
        thread: ThreadId,
        req_id: String,
        allow: bool,
        /// Optional replacement input (e.g. answers for AskUserQuestion).
        #[serde(default)]
        updated_input: Option<serde_json::Value>,
        /// Shown to the model on deny.
        #[serde(default)]
        message: Option<String>,
    },
    MarkRead {
        thread: ThreadId,
    },
    RerollColor {
        thread: ThreadId,
    },
    BringBack {
        thread: ThreadId,
    },
    ListImportable,
    Import {
        backend: String,
        session_id: SessionId,
    },
    GetSettings,
    SetSetting {
        key: String,
        value: String,
    },
    /// Rename a thread (sets `title`).
    SetTitle {
        thread: ThreadId,
        title: String,
    },
    /// Model for the thread's next turns (`None`: Claude Code's default).
    /// Branches started from it later inherit it.
    SetModel {
        thread: ThreadId,
        #[serde(default)]
        model: Option<String>,
    },
    /// Effort for the thread's next turns: `low` | `medium` | `high` |
    /// `xhigh` | `max` (`None`: Claude Code's default).
    SetEffort {
        thread: ThreadId,
        #[serde(default)]
        effort: Option<String>,
    },
    /// Ultracode on or off for the thread's next turns: Claude Code's
    /// standing multi-agent workflow mode (its `ultracode` settings key).
    /// Branches started from it later inherit it.
    SetUltracode {
        thread: ThreadId,
        on: bool,
    },
    /// Speech to text for the composer's dictation button. `audio` is a
    /// recording in standard base64 (WAV, WebM/Opus, Ogg, MP3, M4A, FLAC...),
    /// at most [`MAX_AUDIO_BYTES`] decoded; `mime` is its type when the client
    /// knows it. Answered with [`ServerEvent::Transcription`] (requester only).
    /// Only offered when the Snapshot lists [`features::DICTATION`].
    Transcribe {
        audio: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
    },
    /// Uploads a file (from a client that doesn't share the daemon's disk,
    /// e.g. a phone). `data` is the file's bytes in standard base64, at most
    /// [`MAX_UPLOAD_BYTES`] once decoded. The daemon stores it and answers with
    /// [`ServerEvent::Uploaded`]; the client then mentions the returned path in
    /// a message, as the desktop does for local files. Sessions can read
    /// uploads without a permission prompt.
    Upload {
        name: String,
        data: String,
    },
}

/// Largest recording [`ClientMsg::Transcribe`] accepts, in bytes (decoded).
pub const MAX_AUDIO_BYTES: usize = 24 * 1024 * 1024;

/// Largest file [`ClientMsg::Upload`] accepts, in bytes (decoded). Clients
/// check it before sending: the daemon answers a slightly larger file with
/// an error, but closes the connection on a WebSocket message much larger
/// than this file's base64.
pub const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;

// ---------------------------------------------------------------- daemon → client

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerMsg {
    pub seq: u64,
    #[serde(flatten)]
    pub event: ServerEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // wire type; boxing would leak into every match
pub enum ServerEvent {
    /// Full state. `threads` holds every thread of every tree, flat; build
    /// trees from `tree_id`/`parent_id`. `active` is ids in display order.
    Snapshot {
        protocol: u32,
        threads: Vec<Thread>,
        active: Vec<ThreadId>,
        settings: Vec<(String, String)>,
        /// Optional daemon capabilities, see [`features`].
        #[serde(default)]
        features: Vec<String>,
    },
    ThreadUpdated {
        thread: Thread,
    },
    /// Full transcript of the thread *as shown*: for forks, only what comes
    /// after the fork point.
    Transcript {
        thread: ThreadId,
        messages: Vec<Message>,
    },
    /// Messages appended to an open transcript (e.g. completed blocks).
    MessagesAppended {
        thread: ThreadId,
        messages: Vec<Message>,
    },
    /// Streaming text for a block that has no record yet.
    Delta {
        thread: ThreadId,
        /// See [`live_id`].
        live_id: String,
        kind: DeltaKind,
        text: String,
    },
    /// A live block finished; its record will arrive via `MessagesAppended`
    /// (matched by `api_id`/`block_index`).
    MessageComplete {
        thread: ThreadId,
        live_id: String,
    },
    /// A tool call started or finished (also visible in the transcript).
    ToolEvent {
        thread: ThreadId,
        name: String,
        summary: String,
        done: bool,
    },
    PermissionRequest {
        thread: ThreadId,
        request: PermissionRequest,
    },
    TurnComplete {
        thread: ThreadId,
        is_error: bool,
    },
    BringBackReady {
        parent: ThreadId,
        chip: BringBackChip,
    },
    Importable {
        projects: Vec<ImportableProject>,
    },
    Settings {
        settings: Vec<(String, String)>,
    },
    /// Answer to [`ClientMsg::Transcribe`]: the words, ready to insert.
    Transcription {
        req: Option<u64>,
        text: String,
    },
    /// Answer to [`ClientMsg::Upload`]: where the daemon stored the file
    /// (an absolute path on the daemon's machine).
    Uploaded {
        req: Option<u64>,
        name: String,
        path: String,
    },
    /// Answer to a request that carried `req`. `thread` is set for requests
    /// that create one (NewSession, Fork, Import).
    Ack {
        req: Option<u64>,
        thread: Option<ThreadId>,
    },
    Error {
        req: Option<u64>,
        code: ErrorCode,
        message: String,
        /// For `Overlap`: the existing child whose highlight should flash.
        thread: Option<ThreadId>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    NotFound,
    /// The selection overlaps an existing highlight (D11).
    Overlap,
    /// The passage cannot be branched from (pre-compact, tool output, ...).
    Unanchorable,
    /// Offsets don't match the quote.
    QuoteMismatch,
    Busy,
    Backend,
    Internal,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_msg_wire_shape() {
        let env = ClientEnvelope {
            req: Some(7),
            msg: ClientMsg::SendMessage {
                thread: "t1".into(),
                text: "hi".into(),
            },
        };
        let s = serde_json::to_string(&env).unwrap();
        assert_eq!(
            s,
            r#"{"req":7,"type":"send_message","thread":"t1","text":"hi"}"#
        );
        let back: ClientEnvelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, env);
        // req is optional
        let e: ClientEnvelope = serde_json::from_str(r#"{"type":"list_trees"}"#).unwrap();
        assert_eq!(e.req, None);
        assert_eq!(e.msg, ClientMsg::ListTrees);
    }

    #[test]
    fn server_msg_wire_shape() {
        let m = ServerMsg {
            seq: 3,
            event: ServerEvent::Delta {
                thread: "t".into(),
                live_id: live_id("msg_1", 0),
                kind: DeltaKind::Text,
                text: "he".into(),
            },
        };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(
            s,
            r#"{"seq":3,"type":"delta","thread":"t","live_id":"msg_1#0","kind":"text","text":"he"}"#
        );
        assert_eq!(serde_json::from_str::<ServerMsg>(&s).unwrap(), m);
    }

    #[test]
    fn message_kind_flattens() {
        let m = Message {
            uuid: "u".into(),
            role: Role::Assistant,
            kind: MessageKind::ToolUse {
                tool_use_id: "x".into(),
                name: "Bash".into(),
            },
            markdown: "Bash: ls".into(),
            turn: 0,
            api_id: None,
            block_index: None,
            unanchorable: Some(Unanchorable::NotText),
            timestamp: None,
            is_fork_prompt: false,
            html: None,
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["kind"], "tool_use");
        assert_eq!(v["name"], "Bash");
        assert!(v.get("is_fork_prompt").is_none());
        assert_eq!(serde_json::from_value::<Message>(v).unwrap(), m);
    }

    #[test]
    fn fork_prompt_roundtrip() {
        let p = fork_prompt("line one\n\nline two", "why?");
        assert_eq!(p, "> line one\n>\n> line two\n\nwhy?");
        assert_eq!(strip_fork_prompt(&p, "line one\n\nline two"), Some("why?"));
        assert_eq!(strip_fork_prompt("why?", "x"), None);
    }

    #[test]
    fn anchor_overlap() {
        let a = Anchor {
            parent_id: "p".into(),
            message_uuid: "m".into(),
            fork_at_uuid: None,
            start: 10,
            end: 20,
            quote: String::new(),
            prefix: String::new(),
            suffix: String::new(),
            checkpoint: false,
        };
        assert!(a.overlaps("m", 15, 25));
        assert!(a.overlaps("m", 0, 11));
        assert!(!a.overlaps("m", 20, 30)); // half-open
        assert!(!a.overlaps("m", 0, 10));
        assert!(!a.overlaps("other", 15, 25));
        let cp = Anchor {
            start: 0,
            end: 0,
            checkpoint: true,
            ..a.clone()
        };
        assert!(!cp.overlaps("m", 0, 100), "checkpoints have no passage");
        let v = serde_json::to_value(&a).unwrap();
        assert!(v.get("checkpoint").is_none(), "omitted when false");
        assert!(serde_json::from_value::<Anchor>(v).is_ok());
    }

    #[test]
    fn checkpoint_wire_shape() {
        let m: ClientMsg =
            serde_json::from_str(r#"{"type":"checkpoint","parent":"p","text":"next?"}"#).unwrap();
        assert_eq!(
            m,
            ClientMsg::Checkpoint {
                parent: "p".into(),
                at: None,
                text: "next?".into()
            }
        );
    }
}
