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

pub mod context;
pub mod locate;
pub mod nav;
pub mod selection;
pub mod view;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use burrow_protocol::{
    BringBackChip, ClientEnvelope, ClientMsg, DeltaKind, ErrorCode, ImportableProject, Message,
    ServerEvent, ServerMsg, Thread, ThreadId, ThreadState, Topic, TopicId, TopicStatus, settings,
};

/// Uuid prefix of a prompt shown before its record arrives
/// ([`Model::seed_prompt`]).
pub const SEED: &str = "~sent-";

/// A new revision number. Revisions are unique across every transcript and
/// model in the process, so a revision never names two different contents,
/// even after a transcript is forgotten and loaded again: views can cache by
/// revision alone.
fn next_rev() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A block still streaming (no record yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveBlock {
    pub live_id: String,
    pub kind: DeltaKind,
    pub text: String,
    /// The block finished streaming; its record is on the way.
    pub done: bool,
}

impl LiveBlock {
    /// Whether `m` is this block's record: its `api_id` and `block_index`
    /// make up the live id (see [`burrow_protocol::live_id`]).
    fn is_record(&self, m: &Message) -> bool {
        let Some((api_id, index)) = self.live_id.rsplit_once('#') else {
            return false;
        };
        m.api_id.as_deref() == Some(api_id) && m.block_index.is_some_and(|b| index.parse() == Ok(b))
    }
}

/// A thread's conversation as this client holds it. Only [`Model`] changes
/// the messages, so their revisions and the uuid index stay in step.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    messages: Vec<Message>,
    /// Streaming blocks, drawn after the messages.
    pub live: Vec<LiveBlock>,
    /// The transcript follows the daemon: OpenThread was answered with the
    /// full transcript, and since then the thread hasn't been closed nor the
    /// connection lost. `MessagesAppended` and `TranscriptTail` only apply
    /// to a loaded transcript.
    pub loaded: bool,
    /// Changes whenever the messages do (see [`next_rev`]).
    rev: u64,
    /// One per message: changes only when that message does.
    revs: Vec<u64>,
    /// uuid → index of the first message with that uuid.
    index: HashMap<String, usize>,
}

/// Where the trace of subagent `task` of `thread` is kept among the
/// transcripts: a key no thread id takes (see [`is_trace_key`]).
pub fn trace_key(thread: &str, task: &str) -> String {
    format!("{TRACE_PREFIX}{thread}/{task}")
}

const TRACE_PREFIX: &str = "trace:";

/// The transcript under `key` is a subagent's trace: read-only.
pub fn is_trace_key(key: &str) -> bool {
    key.starts_with(TRACE_PREFIX)
}

impl Transcript {
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Changes whenever the messages change, and is never reused: anything
    /// derived from the messages alone can be cached by it.
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// A revision per message, in message order. A message's revision
    /// changes only when that message does (a full reload that brings it
    /// back unchanged keeps it), so a view of one message can be reused
    /// while its revision holds.
    pub fn message_revs(&self) -> &[u64] {
        &self.revs
    }

    pub fn message(&self, uuid: &str) -> Option<&Message> {
        self.index_of(uuid).map(|i| &self.messages[i])
    }

    pub fn index_of(&self, uuid: &str) -> Option<usize> {
        self.index.get(uuid).copied()
    }

    /// Replaces the messages from `from` on with `new`. Messages that come
    /// back unchanged keep their revision.
    fn splice(&mut self, from: usize, new: &[Message]) {
        let revs: Vec<u64> = new
            .iter()
            .map(|m| match self.index.get(&m.uuid) {
                Some(&i) if self.messages[i] == *m => self.revs[i],
                _ => next_rev(),
            })
            .collect();
        if from == 0 {
            self.index.clear();
        }
        for (i, m) in self.messages.iter().enumerate().skip(from) {
            if self.index.get(&m.uuid) == Some(&i) {
                self.index.remove(&m.uuid);
            }
        }
        self.messages.truncate(from);
        self.revs.truncate(from);
        for (m, rev) in new.iter().zip(revs) {
            self.push(m.clone(), rev);
        }
        self.rev = next_rev();
    }

    /// Adds records, replacing those it already has (same uuid).
    fn append(&mut self, new: &[Message]) {
        let mut changed = false;
        for m in new {
            match self.index.get(&m.uuid) {
                Some(&i) if self.messages[i] == *m => {}
                Some(&i) => {
                    self.messages[i] = m.clone();
                    self.revs[i] = next_rev();
                    changed = true;
                }
                None => {
                    self.push(m.clone(), next_rev());
                    changed = true;
                }
            }
        }
        if changed {
            self.rev = next_rev();
        }
    }

    fn push(&mut self, m: Message, rev: u64) {
        self.index
            .entry(m.uuid.clone())
            .or_insert(self.messages.len());
        self.messages.push(m);
        self.revs.push(rev);
    }

    /// Removes the prompt shown before its record ([`Model::seed_prompt`]),
    /// always the last message, so the daemon's messages line up.
    fn take_seed(&mut self) -> Option<Message> {
        if !self.messages.last()?.uuid.starts_with(SEED) {
            return None;
        }
        let m = self.messages.pop()?;
        self.revs.pop();
        self.index.remove(&m.uuid);
        self.rev = next_rev();
        Some(m)
    }

    /// Puts the seed back after the daemon's messages, until a prompt is
    /// among them: Claude may not have written it yet when the new thread
    /// is first read.
    fn reseed(&mut self, seed: Option<Message>, arrived: &[Message]) {
        let Some(m) = seed else {
            return;
        };
        let prompt = |m: &Message| {
            m.role == burrow_protocol::Role::User && m.kind == burrow_protocol::MessageKind::Text
        };
        if !arrived.iter().any(prompt) {
            self.push(m, next_rev());
            self.rev = next_rev();
        }
    }

    /// Drops the live blocks whose records are among `arrived`. Only records
    /// of the latest turn count (see [`Transcript::latest_turn`]). Blocks
    /// done streaming go too once any record of the latest turn arrives:
    /// the daemon reads the transcript after a block ends, so its record,
    /// if it has one, is among those. Some never match one: Copilot keys
    /// streamed reasoning by an id it doesn't save, and its "Info:" lines
    /// have no record at all.
    fn drop_arrived_live(&mut self, arrived: &[Message]) {
        if !self.live.is_empty() {
            let turn = self.messages.last().map(|m| m.turn);
            let latest: Vec<&Message> = arrived
                .iter()
                .rev()
                .take_while(|m| Some(m.turn) == turn)
                .collect();
            if !latest.is_empty() {
                self.live
                    .retain(|l| !l.done && !latest.iter().any(|m| l.is_record(m)));
            }
        }
    }

    /// The messages of the latest turn, the one a reply streams into. Api
    /// ids are only matched against these: a session resumed by another
    /// process can reuse an earlier turn's ids (fake-claude counts from 1 in
    /// every process).
    fn latest_turn(&self) -> impl Iterator<Item = &Message> {
        let turn = self.messages.last().map(|m| m.turn);
        self.messages
            .iter()
            .rev()
            .take_while(move |m| Some(m.turn) == turn)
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
    /// The transcript missed an update (a `TranscriptTail` past its end)
    /// and stopped following the daemon: open the thread again if it is on
    /// screen.
    OutOfStep(ThreadId),
    /// A bring-back summary this client asked for arrived: it waits in
    /// `parent`'s chips, the one for `child`.
    Summary {
        parent: ThreadId,
        child: ThreadId,
    },
}

/// A bring-back summary asked for and not in yet (SPEC §6.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bringing {
    pub child: ThreadId,
    pub parent: ThreadId,
    /// The BringBack request, to match its Ack or Error.
    pub req: u64,
    /// Its card was closed: the summary is dropped when it arrives.
    pub dismissed: bool,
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
    /// Only [`Model::apply_event`] changes threads, so `children` and
    /// `threads_rev` stay in step with them.
    threads: HashMap<ThreadId, Thread>,
    /// Ids of each thread's children, so finding them doesn't scan every thread.
    children: HashMap<ThreadId, Vec<ThreadId>>,
    /// Changes whenever a thread does (see [`Model::threads_rev`]).
    threads_rev: u64,
    /// In a work window, the hobby threads of agents cleared for work, kept
    /// out of every list but the one that moves them to work
    /// (`ClientMsg::SetWork`, docs/PROFILES.md).
    pub hobby: HashMap<ThreadId, Thread>,
    pub settings: Vec<(String, String)>,
    /// Oldest first.
    pub topics: Vec<Topic>,
    /// The topics' statuses, as far as they have one.
    pub statuses: Vec<TopicStatus>,
    /// Topics whose status is being written.
    pub status_writing: Vec<TopicId>,
    pub transcripts: HashMap<ThreadId, Transcript>,
    /// Bring-back chips waiting in a parent's composer.
    pub chips: HashMap<ThreadId, Vec<BringBackChip>>,
    /// Summaries asked for from this client and not in yet.
    pub bringing: Vec<Bringing>,
    pub importable: Option<Vec<ImportableProject>>,
    pub last_error: Option<LastError>,
    /// Ack'd requests: req id → created thread (NewSession/Fork/Import).
    pub acks: HashMap<u64, Option<ThreadId>>,
    pub last_seq: u64,
    pub protocol: u32,
    pub connected: bool,
    /// Optional daemon capabilities from the Snapshot (`burrow_protocol::features`).
    pub features: Vec<String>,
    /// The models of agents that list theirs at run time
    /// (`backends::lists_models`), by backend.
    pub agent_models: HashMap<String, Vec<burrow_protocol::AgentModel>>,
    /// Changes whenever `agent_models` does, so views drawn from them can
    /// be cached by it.
    pub agent_models_rev: u64,
    /// The agents' quota use, by backend, for those that report it.
    pub usage: HashMap<String, burrow_protocol::AgentUsage>,
    /// Changes whenever `usage` does.
    pub usage_rev: u64,
}

impl Model {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn thread(&self, id: &str) -> Option<&Thread> {
        self.threads.get(id)
    }

    pub fn topic(&self, id: &str) -> Option<&Topic> {
        self.topics.iter().find(|t| t.id == id)
    }

    pub fn status(&self, topic: &str) -> Option<&TopicStatus> {
        self.statuses.iter().find(|s| s.topic == topic)
    }

    /// Every thread of every tree, in no particular order.
    pub fn threads(&self) -> std::collections::hash_map::Values<'_, ThreadId, Thread> {
        self.threads.values()
    }

    /// Changes whenever any thread changes, and is never reused: a view
    /// drawn from threads alone (the left bar) can be cached by it.
    pub fn threads_rev(&self) -> u64 {
        self.threads_rev
    }

    /// Whether the daemon offers an optional capability (`burrow_protocol::features`).
    pub fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    /// The trace of subagent `task` of `thread` (see [`trace_key`]), as
    /// far as it was read.
    pub fn trace(&self, thread: &str, task: &str) -> Option<&Transcript> {
        self.transcripts.get(&trace_key(thread, task))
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
    pub fn children<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a Thread> + 'a {
        self.children
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|c| self.threads.get(c))
    }

    /// A hobby thread a work window was sent, to keep apart
    /// ([`Model::hobby`]).
    fn kept_apart(&self, t: &Thread) -> bool {
        !t.work && self.has_feature(burrow_protocol::features::WORK_WINDOW)
    }

    /// Drops a thread from the lists, keeping the children index in step.
    fn remove_thread(&mut self, id: &str) {
        let hobby = self.hobby.remove(id).is_some();
        let Some(t) = self.threads.remove(id) else {
            if hobby {
                self.threads_rev = next_rev();
            }
            return;
        };
        if let Some(kids) = t.parent_id.and_then(|p| self.children.get_mut(&p)) {
            kids.retain(|k| k != id);
        }
        self.threads_rev = next_rev();
    }

    /// Stores a thread, keeping the children index in step; returns the
    /// previous version. A work window's hobby threads go to
    /// [`Model::hobby`] instead.
    fn put_thread(&mut self, t: Thread) -> Option<Thread> {
        if self.kept_apart(&t) {
            self.remove_thread(&t.id);
            self.hobby.insert(t.id.clone(), t);
            self.threads_rev = next_rev();
            return None;
        }
        self.hobby.remove(&t.id);
        let parent = t.parent_id.clone();
        let id = t.id.clone();
        let prev = self.threads.insert(id.clone(), t);
        let old_parent = prev.as_ref().and_then(|p| p.parent_id.clone());
        if prev.is_none() || old_parent != parent {
            if let Some(kids) = old_parent.and_then(|p| self.children.get_mut(&p)) {
                kids.retain(|k| *k != id);
            }
            if let Some(p) = parent {
                self.children.entry(p).or_default().push(id);
            }
        }
        self.threads_rev = next_rev();
        prev
    }

    /// Forgets the messages of a thread no longer on screen (it was closed),
    /// to free memory. A reply still streaming keeps its live blocks, so the
    /// thread can be opened again mid-reply.
    pub fn forget_transcript(&mut self, id: &str) {
        match self.transcripts.get_mut(id) {
            Some(t) if !t.live.is_empty() => {
                t.splice(0, &[]);
                t.loaded = false;
            }
            Some(_) => {
                self.transcripts.remove(id);
            }
            None => {}
        }
    }

    /// The client sent `CloseThread`: the transcript, if kept, no longer
    /// follows the daemon and is reloaded when the thread is opened again.
    pub fn close_transcript(&mut self, id: &str) {
        if let Some(t) = self.transcripts.get_mut(id) {
            t.loaded = false;
        }
    }

    /// Applies one daemon message. Returns cues for the UI.
    pub fn apply(&mut self, msg: &ServerMsg) -> Vec<Cue> {
        self.last_seq = msg.seq;
        self.apply_event(&msg.event)
    }

    fn set_usage(&mut self, usage: &[burrow_protocol::AgentUsage]) {
        self.usage = usage
            .iter()
            .map(|u| (u.backend.clone(), u.clone()))
            .collect();
        self.usage_rev = next_rev();
    }

    pub fn apply_event(&mut self, ev: &ServerEvent) -> Vec<Cue> {
        let mut cues = Vec::new();
        match ev {
            ServerEvent::Snapshot {
                protocol,
                threads,
                settings,
                features,
                topics,
                statuses,
                agent_models,
                usage,
                ..
            } => {
                self.set_usage(usage);
                self.agent_models = agent_models
                    .iter()
                    .map(|l| (l.backend.clone(), l.models.clone()))
                    .collect();
                self.agent_models_rev = next_rev();
                self.topics = topics.clone();
                self.statuses = statuses.clone();
                self.status_writing.clear();
                self.protocol = *protocol;
                self.features = features.clone();
                self.connected = true;
                self.threads.clear();
                self.children.clear();
                self.hobby.clear();
                // Even with no threads to put: the old ones are gone.
                self.threads_rev = next_rev();
                for t in threads {
                    self.put_thread(t.clone());
                }
                self.settings = settings.clone();
                // Transcripts may be stale after a reconnect: keep them for
                // display but mark them for reloading. Those that only held
                // a reply streaming are done with.
                for t in self.transcripts.values_mut() {
                    t.loaded = false;
                    t.live.clear();
                }
                self.transcripts.retain(|_, t| !t.messages.is_empty());
                // A summary finished while disconnected is lost; one still
                // being written arrives as a card, without being waited for.
                self.bringing.clear();
            }
            ServerEvent::Topics { topics } => {
                self.topics = topics.clone();
                // What is drawn from the threads is grouped by them.
                self.threads_rev = next_rev();
            }
            ServerEvent::AgentUsage { usage } => self.set_usage(usage),
            ServerEvent::AgentModels { list } => {
                self.agent_models
                    .insert(list.backend.clone(), list.models.clone());
                self.agent_models_rev = next_rev();
            }
            ServerEvent::TopicStatuses { statuses, writing } => {
                self.statuses = statuses.clone();
                self.status_writing = writing.clone();
            }
            ServerEvent::ThreadUpdated { thread } => {
                let prev = self.put_thread(thread.clone());
                let was = prev.as_ref().map(|p| p.state);
                if was != Some(ThreadState::NeedsInput) && thread.state == ThreadState::NeedsInput {
                    cues.push(Cue::NeedsInput(thread.id.clone()));
                }
            }
            ServerEvent::ThreadsRemoved { threads } => {
                for id in threads {
                    self.remove_thread(id);
                }
            }
            ServerEvent::Transcript { thread, messages } => {
                let t = self.transcripts.entry(thread.clone()).or_default();
                let seed = t.take_seed();
                t.splice(0, messages);
                t.loaded = true;
                t.drop_arrived_live(messages);
                t.reseed(seed, messages);
            }
            // Appends only apply to a transcript that follows the daemon: one
            // that was closed, or never opened, would end up with a few
            // messages and gaps.
            ServerEvent::MessagesAppended { thread, messages } => {
                if let Some(t) = self.transcripts.get_mut(thread).filter(|t| t.loaded) {
                    let seed = t.take_seed();
                    t.append(messages);
                    t.drop_arrived_live(messages);
                    t.reseed(seed, messages);
                }
            }
            ServerEvent::TranscriptTail {
                thread,
                from,
                messages,
            } => {
                if let Some(t) = self.transcripts.get_mut(thread).filter(|t| t.loaded) {
                    let from = *from as usize;
                    let seed = t.take_seed();
                    if from <= t.messages.len() {
                        t.splice(from, messages);
                        t.drop_arrived_live(messages);
                        t.reseed(seed, messages);
                    } else {
                        t.loaded = false;
                        cues.push(Cue::OutOfStep(thread.clone()));
                    }
                }
            }
            // Deltas reach every client, whether it holds the transcript or
            // not: keeping them lets a thread opened mid-reply show the
            // whole block so far.
            ServerEvent::Delta {
                thread,
                live_id,
                kind,
                text,
            } => {
                let t = self.transcripts.entry(thread.clone()).or_default();
                match t.live.iter_mut().find(|l| l.live_id == *live_id) {
                    Some(l) => l.text.push_str(text),
                    None => {
                        let l = LiveBlock {
                            live_id: live_id.clone(),
                            kind: *kind,
                            text: text.clone(),
                            done: false,
                        };
                        // Not for a late delta of a block whose record is in.
                        if !t.latest_turn().any(|m| l.is_record(m)) {
                            t.live.push(l);
                        }
                    }
                }
            }
            // The blocks streaming when the transcript just opened was read,
            // with their text so far: what this client held of them may lack
            // their start (it connected mid-block).
            ServerEvent::Streaming { thread, blocks } => {
                let t = self.transcripts.entry(thread.clone()).or_default();
                t.live = blocks
                    .iter()
                    .map(|b| LiveBlock {
                        live_id: b.live_id.clone(),
                        kind: b.kind,
                        text: b.text.clone(),
                        done: b.done,
                    })
                    .collect();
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
                    // The reply streaming was all this client held of it.
                    if t.messages.is_empty() && !t.loaded {
                        self.transcripts.remove(thread);
                    }
                }
                cues.push(if *is_error {
                    Cue::Failed(thread.clone())
                } else {
                    Cue::Finished(thread.clone())
                });
            }
            ServerEvent::Trace {
                thread,
                task,
                from,
                messages,
            } => {
                let t = self.transcripts.entry(trace_key(thread, task)).or_default();
                // Behind what it was read from (a reply crossed another
                // request): wait for the next answer.
                if (*from as usize) <= t.messages.len() {
                    t.splice(*from as usize, messages);
                    t.loaded = true;
                }
            }
            ServerEvent::PermissionRequest { .. }
            | ServerEvent::ToolEvent { .. }
            | ServerEvent::Uploaded { .. }
            | ServerEvent::Image { .. }
            | ServerEvent::LinkedImage { .. }
            | ServerEvent::Transcription { .. } => {}
            ServerEvent::BringBackReady { parent, chip } => {
                let asked = self
                    .bringing
                    .iter()
                    .position(|b| b.child == chip.child_id)
                    .map(|i| self.bringing.remove(i));
                if asked.as_ref().is_some_and(|b| b.dismissed) {
                    return cues;
                }
                // One card per branch: a newer summary replaces the older.
                let chips = self.chips.entry(parent.clone()).or_default();
                chips.retain(|c| c.child_id != chip.child_id);
                chips.push(chip.clone());
                if asked.is_some() {
                    cues.push(Cue::Summary {
                        parent: parent.clone(),
                        child: chip.child_id.clone(),
                    });
                }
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
                // A refused BringBack, or its summary failing (that error
                // names the branch, not the request).
                self.bringing.retain(|b| {
                    req.is_none_or(|r| r != b.req)
                        && !(req.is_none() && thread.as_deref() == Some(b.child.as_str()))
                });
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

    /// Whether this client already waits for `child`'s bring-back summary
    /// (its card shows again if it was closed): no need to ask again.
    pub fn awaits_summary(&mut self, child: &str) -> bool {
        match self.bringing.iter_mut().find(|b| b.child == child) {
            Some(b) => {
                b.dismissed = false;
                true
            }
            None => false,
        }
    }

    /// `child`'s bring-back summary was asked for with request `req`. A
    /// summary of it still waiting in the parent is replaced by the new one.
    pub fn bring_back(&mut self, child: &str, req: u64) {
        let Some(parent) = self.thread(child).and_then(|t| t.parent_id.clone()) else {
            return;
        };
        if let Some(c) = self.chips.get_mut(&parent) {
            c.retain(|c| c.child_id != child);
        }
        self.bringing.retain(|b| b.child != child);
        self.bringing.push(Bringing {
            child: child.to_string(),
            parent,
            req,
            dismissed: false,
        });
    }

    /// Summaries `parent` waits for (not dismissed).
    pub fn bringing_to<'a>(&'a self, parent: &'a str) -> impl Iterator<Item = &'a Bringing> + 'a {
        self.bringing
            .iter()
            .filter(move |b| b.parent == parent && !b.dismissed)
    }

    /// Closes the card of a summary being written: it is dropped when it
    /// arrives.
    pub fn dismiss_bringing(&mut self, child: &str) {
        for b in self.bringing.iter_mut().filter(|b| b.child == child) {
            b.dismissed = true;
        }
    }

    /// Removes the summary waiting from `child`; returns it.
    pub fn take_chip(&mut self, parent: &str, child: &str) -> Option<BringBackChip> {
        let v = self.chips.get_mut(parent)?;
        let i = v.iter().position(|c| c.child_id == child)?;
        Some(v.remove(i))
    }

    /// Shows a prompt just sent in a new thread whose transcript hasn't
    /// arrived yet, so it opens on the prompt rather than "Loading…". The
    /// daemon's transcript replaces it.
    pub fn seed_prompt(&mut self, thread: &str, text: &str) {
        let t = self.transcripts.entry(thread.to_string()).or_default();
        if t.loaded || !t.messages.is_empty() {
            return;
        }
        t.splice(
            0,
            &[Message {
                questions: Vec::new(),
                uuid: format!("{SEED}{thread}"),
                role: burrow_protocol::Role::User,
                kind: burrow_protocol::MessageKind::Text,
                markdown: text.to_string(),
                turn: 0,
                api_id: None,
                block_index: None,
                // Not a record yet: nothing branches from it.
                unanchorable: Some(burrow_protocol::Unanchorable::MidTurn),
                timestamp: None,
                is_fork_prompt: false,
                html: None,
                images: Vec::new(),
            }],
        );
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
            title_source: Default::default(),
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
            archived: false,
            todo: false,
            visited_at: 0,
            topic: None,
            topic_set: false,
            queued: Vec::new(),
            steerable: false,
            tasks: Vec::new(),
            workspace: None,
            plan: Vec::new(),
            context: None,
            efforts: Vec::new(),
            work: false,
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
            handover: false,
        });
        t
    }

    pub fn text(uuid: &str, role: Role, md: &str) -> Message {
        Message {
            questions: Vec::new(),
            images: Vec::new(),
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

    /// Adds or replaces a thread, as the daemon's `ThreadUpdated` does.
    pub fn put(m: &mut crate::Model, t: Thread) {
        m.apply_event(&ServerEvent::ThreadUpdated { thread: t });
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
        assert_eq!(t.messages().len(), 2);
        let cues = m.apply(&ev(ServerEvent::TurnComplete {
            thread: "t".into(),
            is_error: false,
        }));
        assert_eq!(cues, vec![Cue::Finished("t".into())]);
    }

    /// Copilot streams reasoning under an id its records don't carry: the
    /// block still goes once it is done and the turn's next records arrive,
    /// not at the end of the turn. One still streaming stays.
    #[test]
    fn finished_blocks_without_a_record_go_when_records_arrive() {
        let mut m = Model::new();
        m.apply(&ev(ServerEvent::Transcript {
            thread: "t".into(),
            messages: vec![text("u1", Role::User, "hi")],
        }));
        m.apply(&ev(ServerEvent::Delta {
            thread: "t".into(),
            live_id: "reasoning-1#0".into(),
            kind: DeltaKind::Thinking,
            text: "hm".into(),
        }));
        m.apply(&ev(ServerEvent::MessageComplete {
            thread: "t".into(),
            live_id: "reasoning-1#0".into(),
        }));
        m.apply(&ev(delta("t", "M2#1", "Stre")));
        m.apply(&ev(ServerEvent::MessagesAppended {
            thread: "t".into(),
            messages: vec![record("a1", "hm", "M1")],
        }));
        let t = m.transcript("t").unwrap();
        assert_eq!(t.live.len(), 1, "the finished reasoning went");
        assert_eq!(t.live[0].live_id, "M2#1", "the streaming block stayed");
    }

    fn record(uuid: &str, md: &str, api_id: &str) -> Message {
        let mut m = text(uuid, Role::Assistant, md);
        m.api_id = Some(api_id.into());
        m.block_index = Some(0);
        m
    }

    fn delta(thread: &str, live_id: &str, text: &str) -> ServerEvent {
        ServerEvent::Delta {
            thread: thread.into(),
            live_id: live_id.into(),
            kind: DeltaKind::Text,
            text: text.into(),
        }
    }

    #[test]
    fn revisions_change_with_content_only() {
        let mut m = Model::new();
        let transcript = |messages: Vec<Message>| ServerEvent::Transcript {
            thread: "t".into(),
            messages,
        };
        m.apply_event(&transcript(vec![
            text("u1", Role::User, "hi"),
            text("a1", Role::Assistant, "hello"),
        ]));
        let t = m.transcript("t").unwrap();
        let (rev, revs) = (t.rev(), t.message_revs().to_vec());
        assert_eq!(revs.len(), 2);
        assert_ne!(revs[0], revs[1]);

        // The same record again changes nothing.
        m.apply_event(&ServerEvent::MessagesAppended {
            thread: "t".into(),
            messages: vec![text("a1", Role::Assistant, "hello")],
        });
        let t = m.transcript("t").unwrap();
        assert_eq!((t.rev(), t.message_revs()), (rev, &revs[..]));

        // A rewritten record: only its own revision moves.
        m.apply_event(&ServerEvent::MessagesAppended {
            thread: "t".into(),
            messages: vec![text("a1", Role::Assistant, "hello there")],
        });
        let t = m.transcript("t").unwrap();
        assert_ne!(t.rev(), rev);
        assert_eq!(t.message_revs()[0], revs[0]);
        assert_ne!(t.message_revs()[1], revs[1]);
        assert_eq!(t.message("a1").unwrap().markdown, "hello there");
        let (rev, revs) = (t.rev(), t.message_revs().to_vec());

        // A full reload keeps the revisions of what came back unchanged.
        m.apply_event(&transcript(vec![
            text("u1", Role::User, "hi"),
            text("a1", Role::Assistant, "hello there"),
            text("u2", Role::User, "and?"),
        ]));
        let t = m.transcript("t").unwrap();
        assert_ne!(t.rev(), rev);
        assert_eq!(t.message_revs()[..2], revs[..]);

        // A tail from 1: a1 replaced by a different message, u2 kept.
        m.apply_event(&ServerEvent::TranscriptTail {
            thread: "t".into(),
            from: 1,
            messages: vec![
                text("a2", Role::Assistant, "other"),
                text("u2", Role::User, "and?"),
            ],
        });
        let t = m.transcript("t").unwrap();
        let uuids: Vec<&str> = t.messages().iter().map(|x| x.uuid.as_str()).collect();
        assert_eq!(uuids, ["u1", "a2", "u2"]);
        assert_eq!(
            t.index_of("a1"),
            None,
            "a replaced message leaves the index"
        );
        assert_eq!((t.index_of("a2"), t.index_of("u2")), (Some(1), Some(2)));
        assert_eq!(t.message_revs()[0], revs[0]);
        assert!(!revs.contains(&t.message_revs()[1]));

        // A transcript dropped and loaded again never reuses a revision.
        let before = m.transcript("t").unwrap().rev();
        m.forget_transcript("t");
        assert!(m.transcript("t").is_none());
        m.apply_event(&transcript(vec![text("u1", Role::User, "hi")]));
        assert!(m.transcript("t").unwrap().rev() > before);
    }

    #[test]
    fn only_a_followed_transcript_takes_appends() {
        let mut m = Model::new();
        let append = |thread: &str| ServerEvent::MessagesAppended {
            thread: thread.into(),
            messages: vec![text("x", Role::Assistant, "late")],
        };
        let tail = |thread: &str, from: u32| ServerEvent::TranscriptTail {
            thread: thread.into(),
            from,
            messages: vec![text("y", Role::Assistant, "tail")],
        };
        // Never opened: nothing is created.
        m.apply_event(&append("t"));
        m.apply_event(&tail("t", 0));
        assert!(m.transcript("t").is_none());

        m.apply_event(&ServerEvent::Transcript {
            thread: "t".into(),
            messages: vec![text("u1", Role::User, "hi")],
        });
        // Closed: kept for show, but no longer updated.
        m.close_transcript("t");
        m.apply_event(&append("t"));
        let t = m.transcript("t").unwrap();
        assert_eq!((t.messages().len(), t.loaded), (1, false));

        // Opened again; a tail past the end leaves it out of step.
        m.apply_event(&ServerEvent::Transcript {
            thread: "t".into(),
            messages: vec![text("u1", Role::User, "hi")],
        });
        assert_eq!(
            m.apply_event(&tail("t", 5)),
            vec![Cue::OutOfStep("t".into())]
        );
        assert!(!m.transcript("t").unwrap().loaded);
        assert!(
            m.apply_event(&tail("t", 0)).is_empty(),
            "one cue, then ignored"
        );
        assert_eq!(m.transcript("t").unwrap().messages()[0].uuid, "u1");
    }

    #[test]
    fn a_thread_opened_mid_block_gets_the_block_so_far() {
        let mut m = Model::new();
        // Connected mid-block: only the words since.
        m.apply_event(&delta("t", "msg_2#0", "across the reconnect"));
        m.apply_event(&ServerEvent::Transcript {
            thread: "t".into(),
            messages: vec![text("u1", Role::User, "hi")],
        });
        m.apply_event(&ServerEvent::Streaming {
            thread: "t".into(),
            blocks: vec![burrow_protocol::StreamingBlock {
                live_id: "msg_2#0".into(),
                kind: DeltaKind::Text,
                text: "A reply streaming across the reconnect".into(),
                done: false,
            }],
        });
        m.apply_event(&delta("t", "msg_2#0", ", whole."));
        let t = m.transcript("t").unwrap();
        assert_eq!(t.live.len(), 1);
        assert_eq!(
            t.live[0].text,
            "A reply streaming across the reconnect, whole."
        );
    }

    #[test]
    fn a_thread_opened_mid_reply_keeps_its_live_blocks() {
        let mut m = Model::new();
        // Deltas arrive for a thread this client doesn't hold.
        m.apply_event(&delta("t", "msg_1#0", "First "));
        m.apply_event(&ServerEvent::MessageComplete {
            thread: "t".into(),
            live_id: "msg_1#0".into(),
        });
        m.apply_event(&delta("t", "msg_2#0", "Still "));
        m.apply_event(&delta("t", "msg_2#0", "going"));
        // Leaving it (forget) keeps the streaming, which is all there is.
        m.forget_transcript("t");
        assert_eq!(m.transcript("t").unwrap().live.len(), 2);
        // Opened: the finished block's record is in the transcript.
        m.apply_event(&ServerEvent::Transcript {
            thread: "t".into(),
            messages: vec![
                text("u1", Role::User, "hi"),
                record("a1", "First block", "msg_1"),
            ],
        });
        let t = m.transcript("t").unwrap();
        assert_eq!(t.live.len(), 1);
        assert_eq!(t.live[0].text, "Still going", "the whole block so far");
        // A late delta of a block whose record is in adds nothing.
        m.apply_event(&delta("t", "msg_1#0", "more"));
        assert_eq!(m.transcript("t").unwrap().live.len(), 1);

        // Forgetting a transcript mid-reply keeps the reply.
        m.forget_transcript("t");
        let t = m.transcript("t").unwrap();
        assert!(t.messages().is_empty() && !t.loaded);
        assert_eq!(t.live[0].text, "Still going");
        // The turn ends: nothing is left of it.
        m.apply_event(&ServerEvent::TurnComplete {
            thread: "t".into(),
            is_error: false,
        });
        assert!(m.transcript("t").is_none());
    }

    #[test]
    fn children_follow_their_threads() {
        let mut m = Model::new();
        let kids = |m: &Model, id: &str| {
            let mut v: Vec<String> = m.children(id).map(|t| t.id.clone()).collect();
            v.sort();
            v
        };
        m.apply_event(&ServerEvent::Snapshot {
            protocol: PROTOCOL_VERSION,
            threads: vec![
                thread("r", None),
                thread("s", None),
                thread("a", Some("r")),
                thread("b", Some("r")),
            ],
            active: vec![],
            settings: vec![],
            features: vec![],
            topics: Vec::new(),
            statuses: Vec::new(),
            agent_models: Vec::new(),
            usage: Vec::new(),
        });
        assert_eq!(kids(&m, "r"), ["a", "b"]);
        let rev = m.threads_rev();
        // An update in place doesn't list a child twice.
        let mut a = thread("a", Some("r"));
        a.title = Some("renamed".into());
        put(&mut m, a);
        assert_eq!(kids(&m, "r"), ["a", "b"]);
        assert_ne!(m.threads_rev(), rev);
        // Moved under another parent.
        put(&mut m, thread("b", Some("s")));
        assert_eq!(
            (kids(&m, "r"), kids(&m, "s")),
            (vec!["a".into()], vec!["b".into()])
        );
        // A new Snapshot starts over.
        m.apply_event(&ServerEvent::Snapshot {
            protocol: PROTOCOL_VERSION,
            threads: vec![thread("r", None), thread("c", Some("r"))],
            active: vec![],
            settings: vec![],
            features: vec![],
            topics: Vec::new(),
            statuses: Vec::new(),
            agent_models: Vec::new(),
            usage: Vec::new(),
        });
        assert_eq!(kids(&m, "r"), ["c"]);
        assert!(kids(&m, "s").is_empty());
        assert_eq!(m.threads().count(), 2);
        // An empty Snapshot (a fresh daemon) takes every thread away: views
        // cached by the revision must not outlive them.
        let rev = m.threads_rev();
        m.apply_event(&ServerEvent::Snapshot {
            protocol: PROTOCOL_VERSION,
            threads: vec![],
            active: vec![],
            settings: vec![],
            features: vec![],
            topics: Vec::new(),
            statuses: Vec::new(),
            agent_models: Vec::new(),
            usage: Vec::new(),
        });
        assert_eq!(m.threads().count(), 0);
        assert_ne!(m.threads_rev(), rev);
    }

    #[test]
    fn a_reply_streams_even_when_its_ids_were_used_before() {
        // A session resumed by another process may reuse the api ids of an
        // earlier turn (fake-claude counts from 1 in every process).
        let mut m = Model::new();
        let turn = |mut x: Message, n: u32| {
            x.turn = n;
            x
        };
        m.apply_event(&ServerEvent::Transcript {
            thread: "t".into(),
            messages: vec![
                turn(text("u1", Role::User, "hi"), 0),
                turn(record("a1", "Hello", "msg_1"), 0),
                turn(text("u2", Role::User, "again"), 1),
            ],
        });
        m.apply_event(&delta("t", "msg_1#0", "Hel"));
        let t = m.transcript("t").unwrap();
        assert_eq!(
            t.live.len(),
            1,
            "the earlier turn's record isn't this block's"
        );
        // Nor does a reload mid-reply, which brings that record again.
        m.apply_event(&ServerEvent::Transcript {
            thread: "t".into(),
            messages: m.transcript("t").unwrap().messages().to_vec(),
        });
        m.apply_event(&delta("t", "msg_1#0", "lo again"));
        let t = m.transcript("t").unwrap();
        assert_eq!(t.live.len(), 1);
        assert_eq!(t.live[0].text, "Hello again");
        // Its own record ends it; a late delta then adds nothing.
        m.apply_event(&ServerEvent::MessagesAppended {
            thread: "t".into(),
            messages: vec![turn(record("a2", "Hello again", "msg_1"), 1)],
        });
        assert!(m.transcript("t").unwrap().live.is_empty());
        m.apply_event(&delta("t", "msg_1#0", "late"));
        assert!(m.transcript("t").unwrap().live.is_empty());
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

    fn chip(child: &str, summary: &str) -> ServerMsg {
        ev(ServerEvent::BringBackReady {
            parent: "root".into(),
            chip: BringBackChip {
                child_id: child.into(),
                color: None,
                quote_excerpt: "q".into(),
                summary: summary.into(),
            },
        })
    }

    #[test]
    fn bring_back_waits_once_and_keeps_one_card_per_branch() {
        let mut m = Model::new();
        put(&mut m, thread("root", None));
        put(&mut m, child("a", "root", "m", 0, 1, "q"));
        assert!(!m.awaits_summary("a"));
        m.bring_back("a", 7);
        assert!(m.awaits_summary("a"), "a second click waits for the same");
        assert_eq!(m.bringing_to("root").count(), 1);
        let cues = m.apply(&chip("a", "one"));
        assert_eq!(
            cues,
            vec![Cue::Summary {
                parent: "root".into(),
                child: "a".into()
            }]
        );
        assert_eq!(m.bringing_to("root").count(), 0);
        // Another client's summary of the same branch replaces it, unasked.
        assert!(m.apply(&chip("a", "two")).is_empty());
        let chips = &m.chips["root"];
        assert_eq!((chips.len(), chips[0].summary.as_str()), (1, "two"));
        // Asking again drops the old one until the new one is in.
        m.bring_back("a", 8);
        assert!(m.chips["root"].is_empty());
        assert!(m.take_chip("root", "a").is_none());
    }

    #[test]
    fn a_dismissed_or_failed_summary_leaves_nothing() {
        let mut m = Model::new();
        put(&mut m, thread("root", None));
        put(&mut m, child("a", "root", "m", 0, 1, "q"));
        put(&mut m, child("b", "root", "m", 2, 3, "r"));
        m.bring_back("a", 1);
        m.dismiss_bringing("a");
        assert_eq!(m.bringing_to("root").count(), 0);
        assert!(m.apply(&chip("a", "late")).is_empty());
        assert!(m.chips.get("root").is_none_or(|c| c.is_empty()));
        // Refused (by request) and failed (by branch, no request).
        m.bring_back("a", 2);
        m.bring_back("b", 3);
        m.apply(&ev(ServerEvent::Error {
            req: Some(2),
            code: ErrorCode::Busy,
            message: "x".into(),
            thread: None,
        }));
        m.apply(&ev(ServerEvent::Error {
            req: None,
            code: ErrorCode::Backend,
            message: "Bring back failed".into(),
            thread: Some("b".into()),
        }));
        assert!(m.bringing.is_empty());
    }

    #[test]
    fn a_seeded_prompt_stays_until_its_record_arrives() {
        let mut m = Model::new();
        put(&mut m, thread("n", None));
        m.seed_prompt("n", "hello");
        let tr = m.transcript("n").unwrap();
        assert_eq!(tr.messages().len(), 1);
        assert!(!tr.loaded && tr.messages()[0].uuid.starts_with(SEED));
        // Read before Claude wrote the prompt: still shown.
        m.apply(&ev(ServerEvent::Transcript {
            thread: "n".into(),
            messages: vec![],
        }));
        assert_eq!(m.transcript("n").unwrap().messages()[0].markdown, "hello");
        m.apply(&ev(ServerEvent::TranscriptTail {
            thread: "n".into(),
            from: 0,
            messages: vec![text("u1", Role::User, "hello")],
        }));
        let tr = m.transcript("n").unwrap();
        let uuids: Vec<_> = tr.messages().iter().map(|m| m.uuid.as_str()).collect();
        assert_eq!(uuids, ["u1"]);
        // Never over a transcript that is in.
        m.seed_prompt("n", "again");
        assert_eq!(m.transcript("n").unwrap().messages().len(), 1);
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
