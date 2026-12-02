//! Burrow's client-side model, independent of any UI toolkit.
//!
//! * [`Model`] — apply every [`ServerMsg`] from the daemon; it keeps threads,
//!   transcripts (with streaming blocks merged in), settings, bring-back chips.
//! * [`view`] — pure derivations the UI draws: trees, Active rows, breadcrumb,
//!   highlights per message, right-bar cards, window title, scroll sync.
//! * [`selection`] — turn a text selection into a `Fork` request, refusing
//!   overlaps (D11) and unanchorable text.
//! * [`locate`] — rendered-text selection → Markdown source byte offsets.
//! * [`nav`] — where Up / Active / highlight clicks go.
//!
//! The UI layer (Rune, or a fallback) owns only rendering and input mapping.

pub mod locate;
pub mod nav;
pub mod selection;
pub mod view;

use std::collections::HashMap;

use burrow_protocol::{
    BringBackChip, ClientEnvelope, ClientMsg, DeltaKind, ErrorCode, ImportableProject, Message,
    ServerEvent, ServerMsg, Thread, ThreadId, ThreadState, live_id, settings,
};

/// A block still streaming (no record yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveBlock {
    pub live_id: String,
    pub kind: DeltaKind,
    pub text: String,
    /// The block finished streaming; its record is on the way.
    pub done: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Transcript {
    pub messages: Vec<Message>,
    /// Streaming blocks, drawn after `messages`.
    pub live: Vec<LiveBlock>,
    /// A full transcript has been received (OpenThread answered).
    pub loaded: bool,
}

impl Transcript {
    pub fn message(&self, uuid: &str) -> Option<&Message> {
        self.messages.iter().find(|m| m.uuid == uuid)
    }
    pub fn index_of(&self, uuid: &str) -> Option<usize> {
        self.messages.iter().position(|m| m.uuid == uuid)
    }
    fn drop_arrived_live(&mut self) {
        let arrived: Vec<String> = self
            .messages
            .iter()
            .filter_map(|m| Some(live_id(m.api_id.as_deref()?, m.block_index?)))
            .collect();
        self.live.retain(|l| !arrived.contains(&l.live_id));
    }
}

/// Something the UI may want to signal (subtle sound, flash). SPEC §6.7.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cue {
    /// A thread finished a turn (successfully).
    Finished(ThreadId),
    NeedsInput(ThreadId),
    Failed(ThreadId),
    /// Flash this highlight (e.g. an overlapping selection was refused).
    Flash(ThreadId),
}

#[derive(Debug, Clone, PartialEq)]
pub struct LastError {
    pub code: ErrorCode,
    pub message: String,
    pub thread: Option<ThreadId>,
    pub req: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct Model {
    pub threads: HashMap<ThreadId, Thread>,
    pub settings: Vec<(String, String)>,
    pub transcripts: HashMap<ThreadId, Transcript>,
    /// Bring-back chips waiting in a parent's composer.
    pub chips: HashMap<ThreadId, Vec<BringBackChip>>,
    pub importable: Option<Vec<ImportableProject>>,
    pub last_error: Option<LastError>,
    /// Ack'd requests: req id → created thread (NewSession/Fork/Import).
    pub acks: HashMap<u64, Option<ThreadId>>,
    pub last_seq: u64,
    pub protocol: u32,
    pub connected: bool,
    /// Optional daemon capabilities from the Snapshot (`burrow_protocol::features`).
    pub features: Vec<String>,
}

impl Model {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn thread(&self, id: &str) -> Option<&Thread> {
        self.threads.get(id)
    }

    /// Whether the daemon offers an optional capability (`burrow_protocol::features`).
    pub fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    pub fn transcript(&self, id: &str) -> Option<&Transcript> {
        self.transcripts.get(id)
    }

    pub fn setting(&self, key: &str) -> &str {
        self.settings
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .or_else(|| {
                settings::defaults()
                    .into_iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v)
            })
            .unwrap_or("")
    }

    pub fn return_to_parent(&self) -> bool {
        self.setting(settings::RETURN_TO_PARENT) != "false"
    }
    pub fn split_children(&self) -> bool {
        self.setting(settings::CHILD_LAYOUT) != "full"
    }
    pub fn sound(&self) -> bool {
        self.setting(settings::SOUND) != "false"
    }
    pub fn dark(&self) -> bool {
        self.dark_with(true)
    }
    /// Theme setting `"dark"`, `"light"` or `"system"` (follow the OS, whose
    /// preference the UI passes in).
    pub fn dark_with(&self, system_dark: bool) -> bool {
        match self.setting(settings::THEME) {
            "light" => false,
            "system" => system_dark,
            _ => true,
        }
    }

    /// Children of `id` (unordered).
    pub fn children<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a Thread> + 'a {
        self.threads
            .values()
            .filter(move |t| t.parent_id.as_deref() == Some(id))
    }

    /// Applies one daemon message. Returns cues for the UI.
    pub fn apply(&mut self, msg: &ServerMsg) -> Vec<Cue> {
        self.last_seq = msg.seq;
        self.apply_event(&msg.event)
    }

    pub fn apply_event(&mut self, ev: &ServerEvent) -> Vec<Cue> {
        let mut cues = Vec::new();
        match ev {
            ServerEvent::Snapshot {
                protocol,
                threads,
                settings,
                features,
                ..
            } => {
                self.protocol = *protocol;
                self.features = features.clone();
                self.connected = true;
                self.threads = threads.iter().map(|t| (t.id.clone(), t.clone())).collect();
                self.settings = settings.clone();
                // Transcripts may be stale after a reconnect: keep them for
                // display but mark them for reloading.
                for t in self.transcripts.values_mut() {
                    t.loaded = false;
                    t.live.clear();
                }
            }
            ServerEvent::ThreadUpdated { thread } => {
                let prev = self.threads.insert(thread.id.clone(), thread.clone());
                let was = prev.as_ref().map(|p| p.state);
                if was != Some(ThreadState::NeedsInput) && thread.state == ThreadState::NeedsInput {
                    cues.push(Cue::NeedsInput(thread.id.clone()));
                }
            }
            ServerEvent::Transcript { thread, messages } => {
                let t = self.transcripts.entry(thread.clone()).or_default();
                t.messages = messages.clone();
                t.loaded = true;
                t.drop_arrived_live();
            }
            ServerEvent::MessagesAppended { thread, messages } => {
                let t = self.transcripts.entry(thread.clone()).or_default();
                for m in messages {
                    match t.messages.iter_mut().find(|x| x.uuid == m.uuid) {
                        Some(x) => *x = m.clone(),
                        None => t.messages.push(m.clone()),
                    }
                }
                t.drop_arrived_live();
            }
            ServerEvent::TranscriptTail {
                thread,
                from,
                messages,
            } => {
                if let Some(t) = self.transcripts.get_mut(thread) {
                    let from = *from as usize;
                    if from <= t.messages.len() {
                        t.messages.truncate(from);
                        t.messages.extend(messages.iter().cloned());
                        t.drop_arrived_live();
                    } else {
                        // Out of step: reload it on the next open.
                        t.loaded = false;
                    }
                }
            }
            ServerEvent::Delta {
                thread,
                live_id,
                kind,
                text,
            } => {
                let t = self.transcripts.entry(thread.clone()).or_default();
                match t.live.iter_mut().find(|l| l.live_id == *live_id) {
                    Some(l) => l.text.push_str(text),
                    None => t.live.push(LiveBlock {
                        live_id: live_id.clone(),
                        kind: *kind,
                        text: text.clone(),
                        done: false,
                    }),
                }
            }
            ServerEvent::MessageComplete { thread, live_id } => {
                if let Some(l) = self
                    .transcripts
                    .get_mut(thread)
                    .and_then(|t| t.live.iter_mut().find(|l| l.live_id == *live_id))
                {
                    l.done = true;
                }
            }
            ServerEvent::TurnComplete { thread, is_error } => {
                // The final records arrive before TurnComplete.
                if let Some(t) = self.transcripts.get_mut(thread) {
                    t.live.clear();
                }
                cues.push(if *is_error {
                    Cue::Failed(thread.clone())
                } else {
                    Cue::Finished(thread.clone())
                });
            }
            ServerEvent::PermissionRequest { .. }
            | ServerEvent::ToolEvent { .. }
            | ServerEvent::Uploaded { .. }
            | ServerEvent::Transcription { .. } => {}
            ServerEvent::BringBackReady { parent, chip } => {
                self.chips
                    .entry(parent.clone())
                    .or_default()
                    .push(chip.clone());
            }
            ServerEvent::Importable { projects } => self.importable = Some(projects.clone()),
            ServerEvent::Settings { settings } => self.settings = settings.clone(),
            ServerEvent::Ack { req, thread } => {
                if let Some(r) = req {
                    self.acks.insert(*r, thread.clone());
                }
            }
            ServerEvent::Error {
                req,
                code,
                message,
                thread,
            } => {
                if *code == ErrorCode::Overlap
                    && let Some(t) = thread
                {
                    cues.push(Cue::Flash(t.clone()));
                }
                self.last_error = Some(LastError {
                    code: *code,
                    message: message.clone(),
                    thread: thread.clone(),
                    req: *req,
                });
            }
        }
        cues
    }

    /// Removes and returns the bring-back chips for a parent's composer.
    pub fn take_chips(&mut self, parent: &str) -> Vec<BringBackChip> {
        self.chips.remove(parent).unwrap_or_default()
    }

    /// Call when the connection drops; the next Snapshot restores state.
    pub fn disconnected(&mut self) {
        self.connected = false;
    }
}

/// Numbers requests so Acks/Errors can be matched.
#[derive(Debug, Default)]
pub struct Requests {
    next: u64,
}

impl Requests {
    pub fn envelope(&mut self, msg: ClientMsg) -> ClientEnvelope {
        self.next += 1;
        ClientEnvelope {
            req: Some(self.next),
            msg,
        }
    }
    pub fn json(&mut self, msg: ClientMsg) -> (u64, String) {
        let env = self.envelope(msg);
        (
            env.req.unwrap(),
            serde_json::to_string(&env).expect("serialize request"),
        )
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use burrow_protocol::*;

    pub fn thread(id: &str, parent: Option<&str>) -> Thread {
        Thread {
            id: id.into(),
            backend: "claude".into(),
            session_id: format!("s-{id}"),
            cwd: "/w".into(),
            tree_id: "root".into(),
            parent_id: parent.map(Into::into),
            title: Some(format!("title {id}")),
            color: None,
            state: ThreadState::Idle,
            unread: false,
            model: None,
            effort: None,
            permission_mode: None,
            imported: false,
            created_at: 0,
            updated_at: 0,
            anchor: None,
            question: None,
            last_answer_line: None,
            pending: None,
            error: None,
            ultracode: false,
        }
    }

    pub fn child(
        id: &str,
        parent: &str,
        msg: &str,
        start: usize,
        end: usize,
        quote: &str,
    ) -> Thread {
        let mut t = thread(id, Some(parent));
        t.anchor = Some(Anchor {
            parent_id: parent.into(),
            message_uuid: msg.into(),
            fork_at_uuid: Some("f".into()),
            start,
            end,
            quote: quote.into(),
            prefix: String::new(),
            suffix: String::new(),
            checkpoint: false,
        });
        t
    }

    pub fn text(uuid: &str, role: Role, md: &str) -> Message {
        Message {
            uuid: uuid.into(),
            role,
            kind: MessageKind::Text,
            markdown: md.into(),
            turn: 0,
            api_id: None,
            block_index: None,
            unanchorable: None,
            timestamp: None,
            is_fork_prompt: false,
            html: None,
        }
    }

    pub fn ev(e: ServerEvent) -> ServerMsg {
        ServerMsg { seq: 1, event: e }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use burrow_protocol::*;

    #[test]
    fn streaming_blocks_merge_into_records() {
        let mut m = Model::new();
        m.apply(&ev(ServerEvent::Transcript {
            thread: "t".into(),
            messages: vec![text("u1", Role::User, "hi")],
        }));
        m.apply(&ev(ServerEvent::Delta {
            thread: "t".into(),
            live_id: "msg_1#0".into(),
            kind: DeltaKind::Text,
            text: "Hel".into(),
        }));
        m.apply(&ev(ServerEvent::Delta {
            thread: "t".into(),
            live_id: "msg_1#0".into(),
            kind: DeltaKind::Text,
            text: "lo".into(),
        }));
        assert_eq!(m.transcript("t").unwrap().live[0].text, "Hello");
        m.apply(&ev(ServerEvent::MessageComplete {
            thread: "t".into(),
            live_id: "msg_1#0".into(),
        }));
        assert!(m.transcript("t").unwrap().live[0].done);
        let mut rec = text("a1", Role::Assistant, "Hello");
        rec.api_id = Some("msg_1".into());
        rec.block_index = Some(0);
        m.apply(&ev(ServerEvent::MessagesAppended {
            thread: "t".into(),
            messages: vec![rec],
        }));
        let t = m.transcript("t").unwrap();
        assert!(t.live.is_empty(), "live block replaced by its record");
        assert_eq!(t.messages.len(), 2);
        let cues = m.apply(&ev(ServerEvent::TurnComplete {
            thread: "t".into(),
            is_error: false,
        }));
        assert_eq!(cues, vec![Cue::Finished("t".into())]);
    }

    #[test]
    fn cues_and_errors() {
        let mut m = Model::new();
        let mut t = thread("t", None);
        m.apply(&ev(ServerEvent::ThreadUpdated { thread: t.clone() }));
        t.state = ThreadState::NeedsInput;
        assert_eq!(
            m.apply(&ev(ServerEvent::ThreadUpdated { thread: t.clone() })),
            vec![Cue::NeedsInput("t".into())]
        );
        assert!(
            m.apply(&ev(ServerEvent::ThreadUpdated { thread: t }))
                .is_empty(),
            "no repeat cue"
        );
        let cues = m.apply(&ev(ServerEvent::Error {
            req: Some(3),
            code: ErrorCode::Overlap,
            message: "x".into(),
            thread: Some("c".into()),
        }));
        assert_eq!(cues, vec![Cue::Flash("c".into())]);
        assert_eq!(m.last_error.as_ref().unwrap().req, Some(3));
    }

    #[test]
    fn settings_fall_back_to_defaults() {
        let mut m = Model::new();
        assert!(m.return_to_parent() && m.split_children() && m.sound() && m.dark());
        m.apply(&ev(ServerEvent::Settings {
            settings: vec![("theme".into(), "light".into())],
        }));
        assert!(!m.dark());
    }

    #[test]
    fn requests_are_numbered() {
        let mut r = Requests::default();
        let (a, s) = r.json(ClientMsg::ListTrees);
        let (b, _) = r.json(ClientMsg::ListTrees);
        assert_eq!((a, b), (1, 2));
        assert_eq!(s, r#"{"req":1,"type":"list_trees"}"#);
    }
}
