//! Burrow UI on Rune (SPEC §6).
//!
//! All state logic lives in `burrow_client` (model, views, selection,
//! navigation). This crate renders it and maps input:
//! * [`State`] wraps `burrow_client::Model` + UI-only state (focus, composer,
//!   pending branch, overlays, current selection).
//! * `ui` draws: left bar (Active + Trees), centre (header, conversation
//!   panes with highlights and checkpoint rows, composer), right bar (cards),
//!   and the modal pages (new session, import, settings).
//! * The connection (native: `conn.rs` in the binary; web: `web.rs`) feeds
//!   `ServerMsg`s into [`State::apply`] and sends what [`State::send`] queues.

#[cfg(not(target_arch = "wasm32"))]
pub mod chime;
pub mod comments;
pub mod demo;
#[cfg(not(target_arch = "wasm32"))]
pub mod dictation;
pub mod editor;
pub mod hosts;
pub mod images;
mod links;
#[cfg(feature = "canvas")]
pub mod map;
#[cfg(feature = "navigator")]
pub mod navigator;
mod ui;
#[cfg(not(target_arch = "wasm32"))]
pub mod uploads;
#[cfg(target_arch = "wasm32")]
mod web;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use burrow_client::nav::{Nav, Target};
use burrow_client::selection::{self, Selection};
use burrow_client::{Cue, Model, Requests, Transcript, view::Item};
use burrow_protocol::{
    ClientMsg, ErrorCode, MessageKind, QueuedMessage, ServerEvent, ServerMsg, ThreadId,
    ThreadState, TopicId, features, settings,
};
use rune::{AppSpec, Cx, El, Live, TextEdit, Tx};

pub use ui::highlight_key;

/// Width below which the layout switches to the phone layout (SPEC §6.10):
/// no right bar, the left bar becomes a drawer.
pub const NARROW_W: f32 = 760.0;

/// A branch waiting for its first question (SPEC §6.2 step 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingBranch {
    /// From a highlighted passage.
    Passage(Selection),
    /// A checkpoint: from the end of a turn of `parent`, no highlight. `at`
    /// is a reply of that turn; `None` means the latest turn.
    Checkpoint {
        parent: ThreadId,
        at: Option<String>,
    },
}

impl PendingBranch {
    pub fn parent(&self) -> &str {
        match self {
            PendingBranch::Passage(s) => &s.thread,
            PendingBranch::Checkpoint { parent, .. } => parent,
        }
    }
}

/// Another agent picked in a thread's composer — for the next message
/// (`ContinueOn`) or for a pending branch (`Fork` / `Checkpoint`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchTo {
    pub thread: ThreadId,
    pub backend: String,
    /// None: Settings default; Some(""): agent's own default.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// None: Settings default; Some("inherit"): agent's own default.
    pub permission: Option<String>,
    pub ultracode: bool,
}

/// Modal pages over the main layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    NewSession,
    Import,
    Settings,
    /// Open a window on another machine (`hosts`).
    Remote,
    /// Name a topic ([`State::topic_form`]).
    Topic,
}

/// What the topic name being typed is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicForm {
    /// A new topic, with this thread's tree in it.
    New(Option<ThreadId>),
    Rename(TopicId),
}

/// Sends one JSON frame; `Err` hands the frame back (kept in the outbox).
pub type Sender = Box<dyn Fn(String) -> Result<(), String>>;

pub struct State {
    pub model: Model,
    pub nav: Nav,
    pub reqs: Requests,
    /// Frames go straight to the connection when one is attached...
    pub out: Option<Sender>,
    /// ...and are kept here otherwise (tests, demo, before connecting).
    pub outbox: Vec<String>,
    pub composer: TextEdit,
    /// What the composer belongs to (see [`State::draft_key`]), and the
    /// drafts left in the others: switching threads keeps each one's
    /// unsent text, files and pending branch, as Claude Code does.
    pub draft_key: String,
    pub drafts: HashMap<String, Draft>,
    pub branch: Option<PendingBranch>,
    /// Validated selection under the floating Branch button.
    pub selection: Option<Selection>,
    /// Tooltip when a selection can't be branched.
    pub selection_hint: Option<&'static str>,
    /// Highlight (child id) to flash, and when the flash started.
    pub flash: Option<(ThreadId, rune::time::Instant)>,
    /// Branches whose composer chip "Refines the conclusion" was closed,
    /// with the conclusion it was closed on (a new one shows it again).
    pub no_refine: HashMap<ThreadId, String>,
    /// User messages whose Burrow note is unfolded.
    pub open_notes: HashSet<String>,
    /// Requests whose Ack should navigate (req id → what to do).
    pub pending_nav: Vec<(u64, AfterAck)>,
    /// Queued messages taken back for editing, by request: they go into the
    /// composer once the daemon confirms they weren't sent yet.
    pub queued_edits: Vec<(u64, QueuedMessage)>,
    /// A thread being started, shown at once until the daemon names it.
    pub opening: Option<Opening>,
    /// Messages sent to threads, shown at the end of them at once until the
    /// daemon has them.
    pub sending: Vec<Sending>,
    pub left_open: bool,
    pub status: String,
    /// Split layout: the parent shown left of the focused child (SPEC §6.1).
    pub split_parent: Option<ThreadId>,
    /// The threads whose earlier turns show above the focused main line
    /// (SPEC §6.2d), top first: open with it.
    pub earlier: Vec<ThreadId>,
    /// Threads open on the daemon (OpenThread sent, no CloseThread since):
    /// the focused thread, the split layout's parent and `earlier`.
    pub opened: Vec<ThreadId>,
    /// Threads closed lately whose transcripts are kept, most recent first,
    /// so going back to one shows it at once (it is reloaded too).
    pub recent: VecDeque<ThreadId>,
    /// Trees (and subtrees) opened with the disclosure toggle; collapsed by default.
    pub expanded: BTreeSet<ThreadId>,
    pub overlay: Option<Overlay>,
    /// Working directory typed in the New session page.
    pub path_edit: TextEdit,
    /// A new root session being composed in this directory.
    pub new_root: Option<String>,
    /// The topic that session is started in.
    pub new_topic: Option<TopicId>,
    /// The topic being named, and its name.
    pub topic_form: TopicForm,
    pub topic_edit: TextEdit,
    /// Thread whose title is being edited, and the edit.
    pub renaming: Option<ThreadId>,
    pub rename_edit: TextEdit,
    /// AskUserQuestion answers: (request id, question index) → picked labels.
    pub picks: HashMap<(String, usize), Vec<String>>,
    /// Free-text "Other" answers, one per question (the tool allows up to 4).
    pub other: [TextEdit; 4],
    /// Expanded project in the Import page.
    pub import_open: Option<String>,
    /// Last error from the daemon, until dismissed.
    pub error: Option<String>,
    /// Window title last set ("(n) Burrow").
    pub title: String,
    /// Interface font setting last applied.
    pub font: String,
    /// Right-bar scroll offset, driven by the conversation's scroll (SPEC §6.6).
    pub bar_offset: Live<[f32; 2]>,
    /// Phase (0..1) of the running-highlight pulse, in steps of 1/12.
    pub pulse: f32,
    /// Phone layout: the left drawer is open.
    pub drawer: bool,
    /// Activity blocks (tool and thinking steps) the user unfolded, by key.
    pub open_activity: HashSet<String>,
    /// Tool steps unfolded to their whole command: (activity key, index).
    pub open_steps: HashSet<(String, usize)>,
    /// The permission request whose whole command is unfolded, by id.
    pub open_permission: Option<String>,
    /// Files to attach to the next message (absolute paths).
    pub attachments: Vec<String>,
    /// Background task panels opened or folded by hand, by thread (else
    /// open while a task runs).
    pub tasks_open: HashMap<ThreadId, bool>,
    /// A subagent's trace shown in place of the conversation of its thread
    /// (thread, task id), opened from the background tasks panel.
    pub trace: Option<(ThreadId, String)>,
    /// That task as last read: when it changes the trace is read again.
    pub trace_task: Option<burrow_protocol::BackgroundTask>,
    /// The second the running tasks' elapsed times were drawn at.
    pub task_second: i64,
    /// Plan panels unfolded or folded by hand, by thread (else folded).
    pub plan_open: HashMap<ThreadId, bool>,
    /// Prompts' images, and the attachments' thumbnails.
    pub images: images::Images,
    /// This window's part in LaTeX math: rendered off the UI thread, it
    /// wakes the window when an equation is ready.
    pub math: rune_kit::math::Client,
    /// Model picker menu is open.
    pub model_menu: bool,
    /// The agent list of the composer's agent pill is open.
    pub agent_menu: bool,
    /// Another agent picked in a thread's composer, with its model, effort,
    /// permissions and ultracode. The next message goes to it — as
    /// `ClientMsg::ContinueOn`, or as a cross-agent `Fork` / `Checkpoint`
    /// while a branch is pending.
    pub switch_to: Option<SwitchTo>,
    /// A message sent via `ContinueOn`, until the daemon answers: (request,
    /// text, files, switch), put back in the composer if it refuses.
    pub switching: Option<(u64, String, Vec<String>, SwitchTo)>,
    /// The search in a picker of listed models (OpenCode's), and the
    /// provider opened there ("" for models without one).
    pub model_filter: TextEdit,
    pub model_provider: Option<String>,
    /// The composer fills the centre column (for long prompts), until sent.
    pub composer_max: bool,
    /// Model and effort for a new root session: None for the Settings
    /// defaults, "" for Claude Code's own (picked in the menu).
    pub new_model: Option<String>,
    pub new_effort: Option<String>,
    /// Permission mode for a new root session: None for the Settings
    /// default, `inherit` for the agent's own (picked in the menu).
    pub new_permission: Option<String>,
    /// Ultracode for the new root session being composed.
    pub new_ultracode: bool,
    /// The agent for the new root session being composed; None: the one
    /// last started in its folder, else the `default_backend` setting.
    pub new_backend: Option<String>,
    /// A file drag from another app is over the conversation (drop highlight).
    pub drop_hover: bool,
    /// User message under the pointer (shows its Edit button).
    pub hover_msg: Option<String>,
    /// Message being edited: (thread, message uuid), and the edit.
    pub editing: Option<(ThreadId, String)>,
    pub edit_text: TextEdit,
    /// Left bar search over sessions.
    pub tree_filter: TextEdit,
    /// The overview's search over topics and sessions.
    pub overview_filter: TextEdit,
    /// Topic groups (by [`burrow_client::view::TopicKind::key`]) the user
    /// opened (`true`) or folded. The others go by how recent they are.
    pub topic_folds: HashMap<String, bool>,
    /// Topic groups showing all their trees, not just the latest.
    pub all_topics: HashSet<String>,
    /// The daemon was told that the overview shows
    /// ([`ClientMsg::WatchStatuses`]), on this connection.
    pub watching: bool,
    /// The left bar's Quiet section is open.
    pub quiet_open: bool,
    /// The left bar's Archived section is open.
    pub archived_open: bool,
    /// The thread menu that is open: a right-click on a thread, or the
    /// arrow beside Up or Mark for parent.
    pub thread_menu: Option<ThreadMenu>,
    /// The text last selected in a conversation, for the Copy of a menu
    /// opened over it (that menu replaces the text's own).
    pub selected_text: Option<String>,
    /// Where that text is in its message's source, when it could be
    /// mapped back: (thread, message, byte range). A comment marks it.
    pub selected_at: Option<(ThreadId, String, std::ops::Range<usize>)>,
    /// Comments for the next message (see `comments`), and the one whose
    /// popover is open.
    pub comments: Vec<comments::Comment>,
    pub comment_edit: Option<comments::CommentEdit>,
    pub next_comment: u64,
    /// Scroll to do once a thread's transcript has arrived: to a child's
    /// highlight, or (None) to the latest message.
    pub pending_scroll: Option<(ThreadId, Option<ThreadId>)>,
    /// Set by the view: the window is narrow (phone layout).
    pub narrow: Cell<bool>,
    /// Conversation items of the transcripts drawn lately, by transcript
    /// revision (see [`State::items`]).
    items: RefCell<Vec<(u64, Rc<[Item]>)>>,
    #[cfg(not(target_arch = "wasm32"))]
    pub chime: chime::Chime,
    /// Dictation's recorder program, found at startup (`setup`); None hides
    /// the mic.
    #[cfg(not(target_arch = "wasm32"))]
    pub recorder: Option<dictation::Recorder>,
    /// The mic button's phase.
    #[cfg(not(target_arch = "wasm32"))]
    pub dictation: dictation::Dictation,
    /// This window is on a remote host's daemon (`--remote`, see `hosts`).
    pub remote: Option<hosts::RemoteHost>,
    /// This computer's code editors (`editor`).
    pub editors: editor::Editors,
    /// Files on their way to a remote daemon (`hosts`).
    pub uploads: hosts::Uploads,
    /// The host typed in the Remote overlay, and the ones it lists.
    pub host_edit: TextEdit,
    pub host_list: Vec<String>,
}

/// A composer left with something in it (see [`State::drafts`]).
pub struct Draft {
    pub text: TextEdit,
    pub attachments: Vec<String>,
    pub branch: Option<PendingBranch>,
    pub comments: Vec<comments::Comment>,
}

/// A new session or branch whose request is on its way: the centre shows
/// its prompt and a spinner at once, and the thread itself once the
/// daemon's Ack names it. Going elsewhere first drops it (the thread
/// still appears in the left bar).
#[derive(Debug, Clone, PartialEq)]
pub struct Opening {
    pub req: u64,
    /// The header: the new session's folder, or "New branch".
    pub title: String,
    pub prompt: String,
    /// The prompt's files, shown with it (images as thumbnails) and given
    /// back with it if the daemon refuses.
    pub attachments: Vec<String>,
    /// A passage branch's quote, pinned above the prompt.
    pub quote: Option<String>,
    /// What was being composed, given back with the prompt if the daemon
    /// refuses.
    pub retry: Retry,
}

/// A message sent to an idle thread. Its prompt shows at the end of the
/// conversation as soon as it is sent: the thread's own copy only comes
/// once the agent has it in its session file, after resuming the agent if
/// it had stopped. Gone once that copy (or the thread's queue) has it,
/// and given back to the composer if the daemon refuses it.
#[derive(Debug, Clone, PartialEq)]
pub struct Sending {
    pub req: u64,
    pub thread: ThreadId,
    pub text: String,
    pub attachments: Vec<String>,
    /// The thread's prompts when it was sent: one more is this one.
    prompts: usize,
    acked: bool,
}

/// The prompts in `thread`'s transcript as this client holds it.
fn prompt_count(model: &Model, thread: &str) -> usize {
    model.transcript(thread).map_or(0, |t| {
        t.messages()
            .iter()
            .filter(|m| m.role == burrow_protocol::Role::User && m.kind == MessageKind::Text)
            .count()
    })
}

/// An open thread menu (see [`State::thread_menu`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadMenu {
    pub thread: ThreadId,
    /// Where it opens, in window points.
    pub at: (f32, f32),
    pub kind: MenuKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKind {
    /// Right-click on a thread: open, bring back, regenerate its name,
    /// archive.
    Thread,
    /// The topics to file a thread under ("Move to topic" in its menu).
    MoveTo,
    /// The agents a thread can continue on ("Continue on another agent").
    /// Right-click on a topic: `thread` is the topic's id here.
    Topic,
    /// The same menu, from the topic's button in the overview.
    TopicButton,
    /// Right-click on a message's text off any highlight: just Copy.
    Text,
    /// The arrow beside Up: "Up and archive".
    Up,
    /// The arrow beside Mark for parent: Conclude, "Mark and archive".
    Mark,
    /// The arrow beside the editor button: the app to open the folder
    /// with, the other folders, and the files the agent changed lately.
    Editor,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Retry {
    NewRoot {
        cwd: String,
        topic: Option<TopicId>,
        model: Option<String>,
        effort: Option<String>,
        permission: Option<String>,
        ultracode: bool,
        backend: Option<String>,
    },
    Branch(PendingBranch, Option<SwitchTo>),
    /// An edited message: (thread, message uuid).
    Edit(ThreadId, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterAck {
    /// A fork (passage or checkpoint) was sent from a branch composer.
    ForkSent,
    /// A new root session was created.
    NewRoot,
    /// An existing Claude Code session was imported.
    Imported,
    /// An edited message started a branch (or session): open it.
    Edited,
    /// A message went to another agent: its thread takes the old one's
    /// place on screen.
    Switched,
}

impl Default for State {
    fn default() -> Self {
        State {
            model: Model::new(),
            nav: Nav::default(),
            reqs: Requests::default(),
            out: None,
            outbox: Vec::new(),
            composer: TextEdit::new(""),
            draft_key: String::new(),
            drafts: HashMap::new(),
            branch: None,
            selection: None,
            selection_hint: None,
            flash: None,
            no_refine: HashMap::new(),
            open_notes: HashSet::new(),
            pending_nav: Vec::new(),
            queued_edits: Vec::new(),
            sending: Vec::new(),
            tasks_open: HashMap::new(),
            trace: None,
            trace_task: None,
            task_second: 0,
            plan_open: HashMap::new(),
            images: images::Images::default(),
            math: rune_kit::math::Client::default(),
            opening: None,
            left_open: true,
            status: "connecting…".into(),
            split_parent: None,
            earlier: Vec::new(),
            opened: Vec::new(),
            recent: VecDeque::new(),
            expanded: BTreeSet::new(),
            overlay: None,
            path_edit: TextEdit::new(""),
            new_root: None,
            new_topic: None,
            topic_form: TopicForm::New(None),
            topic_edit: TextEdit::new(""),
            renaming: None,
            rename_edit: TextEdit::new(""),
            picks: HashMap::new(),
            other: std::array::from_fn(|_| TextEdit::new("")),
            import_open: None,
            error: None,
            title: "Burrow".into(),
            font: "noto".into(),
            bar_offset: Live::new([0.0, 0.0]),
            pulse: 0.0,
            drawer: false,
            open_activity: HashSet::new(),
            open_steps: HashSet::new(),
            open_permission: None,
            attachments: Vec::new(),
            model_menu: false,
            agent_menu: false,
            switch_to: None,
            switching: None,
            model_filter: TextEdit::new(""),
            model_provider: None,
            composer_max: false,
            new_model: None,
            new_effort: None,
            new_permission: None,
            new_ultracode: false,
            new_backend: None,
            drop_hover: false,
            hover_msg: None,
            editing: None,
            edit_text: TextEdit::new(""),
            tree_filter: TextEdit::new(""),
            overview_filter: TextEdit::new(""),
            topic_folds: HashMap::new(),
            all_topics: HashSet::new(),
            watching: false,
            quiet_open: false,
            archived_open: false,
            thread_menu: None,
            selected_text: None,
            selected_at: None,
            comments: Vec::new(),
            comment_edit: None,
            next_comment: 0,
            pending_scroll: None,
            narrow: Cell::new(false),
            items: RefCell::new(Vec::new()),
            #[cfg(not(target_arch = "wasm32"))]
            chime: chime::Chime::default(),
            #[cfg(not(target_arch = "wasm32"))]
            recorder: None,
            #[cfg(not(target_arch = "wasm32"))]
            dictation: dictation::Dictation::Idle,
            remote: None,
            editors: editor::Editors::default(),
            uploads: hosts::Uploads::default(),
            host_edit: TextEdit::new(""),
            host_list: Vec::new(),
        }
    }
}

const FLASH: Duration = Duration::from_millis(1200);

/// Transcripts kept after their thread leaves the screen (see `recent`).
const RECENT: usize = 3;

/// Item lists cached: one per conversation pane.
const PANES: usize = 2;

impl State {
    pub fn focused(&self) -> Option<&str> {
        self.nav.focus.as_deref()
    }

    pub fn send(&mut self, msg: ClientMsg) -> u64 {
        let (req, json) = self.reqs.json(msg);
        match &self.out {
            Some(out) => {
                if let Err(frame) = out(json) {
                    self.outbox.push(frame);
                }
            }
            None => self.outbox.push(json),
        }
        req
    }

    /// Frames queued while disconnected went out on a connection that then
    /// dropped before any of its messages were handled (or one was given
    /// up): what they asked is answered on no connection. Comes before the
    /// [`Self::disconnected`] of that connection.
    pub fn answers_lost(&mut self) {
        // Messages it didn't take: back to the composer. Those it took show
        // in the transcripts the next connection opens.
        for m in std::mem::take(&mut self.sending) {
            if !m.acked {
                self.give_back(m);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.dictation_answer_lost();
    }

    /// The connection to burrowd dropped (it reconnects by itself).
    pub fn disconnected(&mut self) {
        self.model.disconnected();
        self.watching = false;
        // Taken, or given back by `answers_lost`: the transcripts opened on
        // the next connection show them.
        self.sending.clear();
        // Its answer is lost with the connection, if it was sent at all.
        if self.opening.is_some() {
            self.retry_opening(
                "The connection to burrowd dropped before it answered. If the new thread \
                 shows in the left bar, it started after all."
                    .into(),
            );
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.dictation_disconnected();
        self.uploads_lost();
    }

    /// Attaches a connection; anything queued before goes out first.
    pub fn attach(&mut self, out: Sender) {
        let queued = std::mem::take(&mut self.outbox);
        for f in queued {
            if let Err(f) = out(f) {
                self.outbox.push(f);
            }
        }
        self.out = Some(out);
    }

    pub fn go(&mut self, t: Target, tx: &mut Tx) {
        self.switch_draft(t.focus.clone());
        for r in t.requests.clone() {
            if let ClientMsg::OpenThread { thread } = &r
                && !self.needs_open(thread)
            {
                continue;
            }
            self.send(r);
        }
        if self.model.has_feature(features::VISITS) {
            self.send(ClientMsg::Visit {
                thread: t.focus.clone(),
            });
        }
        if self.nav.focus.as_deref() != Some(t.focus.as_str()) || self.new_root.is_some() {
            self.renaming = None;
        }
        if self.trace.as_ref().is_some_and(|(th, _)| *th != t.focus) {
            self.close_trace();
        }
        // A pending branch belongs to the thread it starts from.
        if self.branch.as_ref().is_some_and(|b| {
            b.parent() != t.focus && b.parent() != t.split_parent.as_deref().unwrap_or("")
        }) {
            self.branch = None;
        }
        self.new_root = None;
        self.drop_opening();
        self.selection = None;
        self.drawer = false;
        self.split_parent = t.split_parent.clone();
        if let Some(p) = &t.split_parent
            && self.needs_open(p)
        {
            self.send(ClientMsg::OpenThread { thread: p.clone() });
        }
        self.sync_earlier(true);
        if let Some(child) = &t.scroll_to_highlight {
            self.flash = Some((child.clone(), rune::time::now()));
        }
        // A transcript kept from an earlier visit shows at once, and is
        // scrolled again once its reload arrives.
        let held = self.model.transcript(&t.focus);
        let loaded = held.is_some_and(|x| x.loaded);
        if held.is_some_and(|x| x.loaded || !x.messages().is_empty()) {
            scroll_to(tx, &t.focus, t.scroll_to_highlight.as_deref());
        }
        self.pending_scroll = (!loaded).then(|| (t.focus.clone(), t.scroll_to_highlight.clone()));
        if t.focus_composer {
            tx.focus("composer-input", false);
        }
    }

    /// The earlier turns the focused main line `thread` shows above its own
    /// (SPEC §6.2d). None beside its parent in the split layout: the
    /// parent shows there.
    pub(crate) fn earlier_parts(&self, thread: &str) -> Vec<burrow_client::view::Earlier> {
        if self.split_parent.is_some() {
            return Vec::new();
        }
        burrow_client::view::main_earlier(&self.model, thread)
    }

    /// Opens what the focused main line shows above it (`earlier`), and
    /// keeps open only what is on screen: on every `go` (`all`), else when
    /// the main lines changed.
    fn sync_earlier(&mut self, all: bool) {
        let want: Vec<ThreadId> = self
            .focused()
            .map(|f| self.earlier_parts(f))
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.thread)
            .collect();
        if !all && want == self.earlier {
            return;
        }
        for id in &want {
            if self.needs_open(id) {
                self.send(ClientMsg::OpenThread { thread: id.clone() });
            }
        }
        self.earlier = want;
        self.keep_open(self.visible().map(str::to_string).collect());
    }

    /// Leaves the New session page for the thread behind it.
    pub fn cancel_new_root(&mut self) {
        self.switch_draft(self.nav.focus.clone().unwrap_or_default());
        self.new_root = None;
    }

    /// Keeps the composer's text, files and pending branch as the draft of
    /// what it was writing to, and brings back `key`'s (a thread id, or
    /// [`new_root_key`]); nothing changes if that is where it already is.
    fn switch_draft(&mut self, key: String) {
        if key == self.draft_key {
            return;
        }
        self.close_comment();
        let old = std::mem::replace(&mut self.draft_key, key);
        let draft = Draft {
            text: std::mem::replace(&mut self.composer, TextEdit::new("")),
            attachments: std::mem::take(&mut self.attachments),
            branch: self.branch.take(),
            comments: std::mem::take(&mut self.comments),
        };
        if draft.text.text.trim().is_empty()
            && draft.attachments.is_empty()
            && draft.branch.is_none()
            && draft.comments.is_empty()
        {
            self.drafts.remove(&old);
        } else {
            self.drafts.insert(old, draft);
        }
        if let Some(d) = self.drafts.remove(&self.draft_key) {
            self.composer = d.text;
            self.attachments = d.attachments;
            self.branch = d.branch;
            self.comments = d.comments;
        }
    }

    /// Whether showing `id` takes an OpenThread. Not for a thread open here
    /// and following the daemon already: the daemon would send its whole
    /// transcript again. Nor while disconnected: the next connection's
    /// Snapshot opens what is on screen then.
    fn needs_open(&self, id: &str) -> bool {
        self.model.connected
            && !(self.opened.iter().any(|o| o == id)
                && self.model.transcript(id).is_some_and(|t| t.loaded))
    }

    /// Closes the split layout's parent pane.
    pub fn close_split(&mut self) {
        self.split_parent = None;
        self.keep_open(self.nav.focus.iter().cloned().collect());
    }

    /// `visible` are now the threads on screen: the others opened before
    /// are closed (CloseThread), so the daemon stops sending their updates
    /// and can drop its copy. The last few closed keep their transcripts
    /// here for going back; older ones are forgotten.
    fn keep_open(&mut self, visible: Vec<ThreadId>) {
        for id in std::mem::take(&mut self.opened) {
            if !visible.contains(&id) {
                self.send(ClientMsg::CloseThread { thread: id.clone() });
                self.model.close_transcript(&id);
                self.recent.retain(|r| *r != id);
                self.recent.push_front(id);
            }
        }
        self.recent.retain(|r| !visible.contains(r));
        while self.recent.len() > RECENT {
            if let Some(old) = self.recent.pop_back() {
                self.model.forget_transcript(&old);
            }
        }
        self.opened = visible;
    }

    /// The conversation items of `tr`, built again only when its messages
    /// change: building them walks every message.
    pub(crate) fn items(&self, tr: &Transcript) -> Rc<[Item]> {
        let mut cache = self.items.borrow_mut();
        let items = match cache.iter().position(|(rev, _)| *rev == tr.rev()) {
            Some(i) => cache.remove(i).1,
            None => burrow_client::view::transcript_items(tr.messages()).into(),
        };
        cache.insert(0, (tr.rev(), items.clone()));
        cache.truncate(PANES);
        items
    }

    /// Opens a child thread (highlight click, card, checkpoint chip).
    pub fn open_child(&mut self, child: &str, tx: &mut Tx) {
        let desktop = !self.narrow.get();
        let t = self.nav.open_child(&self.model, child, desktop);
        self.go(t, tx);
    }

    /// Shows subagent `task`'s trace in place of `thread`'s conversation
    /// (the thread focused), or goes back to the conversation when it is
    /// the one shown.
    pub fn toggle_trace(&mut self, thread: &str, task: &str) {
        let shown = self
            .trace
            .as_ref()
            .is_some_and(|(th, t)| th == thread && t == task);
        self.close_trace();
        if shown {
            return;
        }
        self.trace = Some((thread.to_string(), task.to_string()));
        self.trace_task = self.task_of(thread, task);
        self.read_trace(0);
    }

    /// Back to the conversation; the trace is let go.
    pub fn close_trace(&mut self) {
        if let Some((th, task)) = self.trace.take() {
            self.model
                .forget_transcript(&burrow_client::trace_key(&th, &task));
        }
        self.trace_task = None;
    }

    /// The task of a trace; for a workflow agent, its workflow.
    fn task_of(&self, thread: &str, task: &str) -> Option<burrow_protocol::BackgroundTask> {
        let tasks = &self.model.thread(thread)?.tasks;
        tasks
            .iter()
            .find(|t| t.id == task)
            .or_else(|| {
                let (workflow, _) = burrow_protocol::tasks::split_workflow_agent_id(task)?;
                tasks.iter().find(|t| t.id == workflow)
            })
            .cloned()
    }

    /// Asks for the open trace from message `from` on.
    fn read_trace(&mut self, from: u32) {
        if let Some((thread, task)) = self.trace.clone() {
            self.send(ClientMsg::ReadTrace { thread, task, from });
        }
    }

    /// The open trace's task changed (a tool call, its end): read what it
    /// added. A new connection reads it whole.
    fn follow_trace(&mut self, ev: &ServerEvent) {
        let Some((thread, task)) = self.trace.clone() else {
            return;
        };
        match ev {
            ServerEvent::Snapshot { .. } => self.read_trace(0),
            ServerEvent::ThreadUpdated { thread: t } if t.id == thread => {
                let now = self.task_of(&thread, &task);
                if now != self.trace_task {
                    self.trace_task = now;
                    let held = self
                        .model
                        .trace(&thread, &task)
                        .map_or(0, |t| t.messages().len());
                    // The last message may still change (its tool result
                    // arrives with the next one): read from it again.
                    self.read_trace(held.saturating_sub(1) as u32);
                }
            }
            _ => {}
        }
    }

    pub fn open(&mut self, thread: &str, tx: &mut Tx) {
        let t = self.nav.open(&self.model, thread);
        self.go(t, tx);
    }

    /// Opens the thread itself, not the main line it goes on in (the
    /// original line's chip in a main branch, SPEC §6.2d).
    pub fn open_exact(&mut self, thread: &str, tx: &mut Tx) {
        let t = self.nav.open_exact(&self.model, thread);
        self.go(t, tx);
    }

    /// Applies one daemon message (called from the connection). Returns
    /// whether the screen may need redrawing: false for a message that
    /// changes nothing the view draws (see [`State::unseen`]), so the
    /// connection can skip building the view for it.
    pub fn apply(&mut self, msg: &ServerMsg, tx: &mut Tx) -> bool {
        // The first message of a connection (its Snapshot).
        let fresh = !self.model.connected;
        let cues = self.model.apply(msg);
        for c in cues {
            match c {
                Cue::Flash(child) => self.flash = Some((child, rune::time::now())),
                Cue::NeedsInput(id) if self.focused() == Some(id.as_str()) => {
                    // Bring the permission / question card into view.
                    tx.scroll_to_bottom(ui::scroll_key(&id));
                }
                Cue::Finished(id) | Cue::NeedsInput(id) => {
                    self.cue_sound(&id, c_kind(&self.model, &id))
                }
                Cue::Failed(_) => {}
                Cue::OutOfStep(id) => {
                    if self.visible().any(|v| v == id) {
                        self.send(ClientMsg::OpenThread { thread: id });
                    }
                }
            }
        }
        // The answer to an OpenThread sent before the thread left the
        // screen: it was closed since, so no update will follow.
        if let ServerEvent::Transcript { thread, .. } = &msg.event
            && !self.visible().any(|v| v == thread)
        {
            if self.recent.contains(thread) {
                self.model.close_transcript(thread);
            } else {
                self.model.forget_transcript(thread);
            }
        }
        match &msg.event {
            ServerEvent::Transcript { thread, .. }
                if self
                    .pending_scroll
                    .as_ref()
                    .is_some_and(|(t, _)| t == thread) =>
            {
                let (t, hl) = self.pending_scroll.take().unwrap();
                scroll_to(tx, &t, hl.as_deref());
            }
            ServerEvent::Ack {
                req: Some(r),
                thread,
            } => {
                if let Some(pos) = self.queued_edits.iter().position(|(q, _)| q == r) {
                    let (_, q) = self.queued_edits.remove(pos);
                    self.restore_to_composer(&[q]);
                }
                if let Some(m) = self.sending.iter_mut().find(|m| m.req == *r) {
                    m.acked = true;
                }
                if let Some(pos) = self.pending_nav.iter().position(|(q, _)| q == r) {
                    let (_, what) = self.pending_nav.remove(pos);
                    // The new thread opens on the prompt shown meanwhile.
                    let opened = self.opening.take_if(|o| o.req == *r);
                    if let (Some(o), Some(id)) = (&opened, thread) {
                        self.model.seed_prompt(id, &o.prompt);
                    }
                    if let Some(id) = thread.clone() {
                        let target = match what {
                            AfterAck::ForkSent => {
                                // "Return to parent after sending" (default on), else open the child.
                                self.nav
                                    .after_send_in_branch(&self.model, &id)
                                    .unwrap_or_else(|| {
                                        self.nav.open_child(&self.model, &id, !self.narrow.get())
                                    })
                            }
                            AfterAck::NewRoot | AfterAck::Imported => {
                                self.nav.open(&self.model, &id)
                            }
                            AfterAck::Switched => {
                                self.switching = None;
                                self.nav.open(&self.model, &id)
                            }
                            AfterAck::Edited => match self.model.thread(&id) {
                                Some(t) if t.parent_id.is_some() => {
                                    self.nav.open_child(&self.model, &id, !self.narrow.get())
                                }
                                _ => self.nav.open(&self.model, &id),
                            },
                        };
                        self.go(target, tx);
                    }
                }
            }
            ServerEvent::Error {
                req, code, message, ..
            } => {
                if let Some(r) = req {
                    self.pending_nav.retain(|(q, _)| q != r);
                    self.queued_edits.retain(|(q, _)| q != r);
                    if let Some((_, text, files, sw)) = self.switching.take_if(|(q, ..)| q == r) {
                        let draft = self.composer.text.trim().to_string();
                        self.composer = TextEdit::new(if draft.is_empty() {
                            text
                        } else {
                            format!("{text}\n\n{draft}")
                        });
                        self.add_attachments(files);
                        if self.switch_to.is_none() {
                            self.switch_to = Some(sw);
                        }
                    }
                    if let Some(pos) = self.sending.iter().position(|m| m.req == *r) {
                        let m = self.sending.remove(pos);
                        self.give_back(m);
                    }
                }
                if self.opening.as_ref().is_some_and(|o| Some(o.req) == *req) {
                    self.retry_opening(message.clone());
                } else if *code != ErrorCode::Overlap && !self.images.is_linked(*req) {
                    self.error = Some(message.clone());
                }
            }
            ServerEvent::Snapshot { .. } => {
                self.status = String::new();
                if let Some(f) = self.nav.focus.clone() {
                    // Re-open what is on screen on a new connection. One
                    // that fell behind gets a Snapshot again, and fresh
                    // copies of the transcripts it has open with it.
                    if fresh {
                        self.send(ClientMsg::OpenThread { thread: f });
                        if let Some(p) = self.split_parent.clone() {
                            self.send(ClientMsg::OpenThread { thread: p });
                        }
                        for e in self.earlier.clone() {
                            self.send(ClientMsg::OpenThread { thread: e });
                        }
                    }
                    self.opened = self.visible().map(str::to_string).collect();
                }
                // Nothing focused: the overview shows.
            }
            _ => {}
        }
        self.follow_trace(&msg.event);
        // A main line made or given back while on screen.
        if matches!(
            msg.event,
            ServerEvent::ThreadUpdated { .. } | ServerEvent::ThreadsRemoved { .. }
        ) {
            self.sync_earlier(false);
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.dictation_reply(&msg.event, tx);
        self.upload_reply(&msg.event);
        // A thread finishing while it's on screen has been seen.
        if let ServerEvent::ThreadUpdated { thread } = &msg.event
            && thread.unread
            && (self.focused() == Some(thread.id.as_str())
                || self.split_parent.as_deref() == Some(thread.id.as_str()))
        {
            self.send(ClientMsg::MarkRead {
                thread: thread.id.clone(),
            });
        }
        // Interface font (Settings).
        let font = self
            .model
            .setting(burrow_protocol::settings::UI_FONT)
            .to_string();
        if font != self.font {
            tx.set_font_families(ui::theme::sans_families(&font), "ui-monospace");
            self.font = font;
        }
        // Window title "(n) Burrow" (SPEC §6.7).
        let work = self.model.has_feature(features::WORK_WINDOW);
        ui::theme::set_work(work);
        let mut title = burrow_client::view::window_title(&self.model);
        if work {
            title.push_str(" · Work");
        }
        if let Some(r) = &self.remote {
            title = format!("{title} — {}", r.host);
        }
        if title != self.title {
            tx.set_title(title.clone());
            self.title = title;
        }
        let mut image = self.images.on_event(&msg.event);
        // Thumbnails of the images in what arrived, for what is on screen.
        if let ServerEvent::Transcript { thread, .. }
        | ServerEvent::MessagesAppended { thread, .. }
        | ServerEvent::TranscriptTail { thread, .. } = &msg.event
            && self.visible().any(|v| v == thread)
        {
            self.want_images(&thread.clone());
        }
        if image && self.images.shown.is_some() {
            image = true;
        }
        let sent = self.settle_sending();
        image || sent || !self.unseen(&msg.event)
    }

    /// Drops the messages being sent that their thread now shows: in its
    /// transcript, in its queue, or as the error that stopped them (once
    /// taken: until then, the error may be the last turn's). True if any
    /// was.
    fn settle_sending(&mut self) -> bool {
        let n = self.sending.len();
        let model = &self.model;
        self.sending.retain(|m| {
            model.thread(&m.thread).is_some_and(|t| {
                !(m.acked && t.state == ThreadState::Error)
                    && !t.queued.iter().any(|q| q.text == m.text)
                    && prompt_count(model, &m.thread) <= m.prompts
            })
        });
        self.sending.len() != n
    }

    /// A message the daemon didn't take goes back into its thread's
    /// composer, before what is being written there.
    fn give_back(&mut self, m: Sending) {
        let q = QueuedMessage {
            id: String::new(),
            text: m.text,
            attachments: m.attachments,
            refine: false,
            skip_wait: false,
        };
        if self.focused() == Some(m.thread.as_str()) && self.new_root.is_none() {
            self.restore_to_composer(&[q]);
        } else {
            let d = self.drafts.entry(m.thread).or_insert_with(|| Draft {
                text: TextEdit::new(""),
                attachments: Vec::new(),
                branch: None,
                comments: Vec::new(),
            });
            let draft = d.text.text.trim();
            let text = if draft.is_empty() {
                q.text
            } else {
                format!("{}\n\n{draft}", q.text)
            };
            d.text = TextEdit::new(text);
            for p in q.attachments {
                if !d.attachments.contains(&p) {
                    d.attachments.push(p);
                }
            }
        }
    }

    /// Asks the daemon for the thumbnails of `thread`'s images it hasn't
    /// sent yet.
    fn want_images(&mut self, thread: &str) {
        let linked = self.model.has_feature(features::LINKED_IMAGES);
        let Some(tr) = self.model.transcript(thread) else {
            return;
        };
        let wanted = self.images.missing(thread, tr.messages(), linked);
        for (key, msg) in wanted {
            let r = self.send(msg);
            self.images.asked(key, r);
        }
    }

    /// Shows image `pic` of message `uuid` whole (asking for it first).
    pub fn show_image(&mut self, thread: &str, uuid: &str, pic: images::Pic) {
        let key = (thread.to_string(), uuid.to_string(), pic, true);
        if !self.images.has(&key) {
            let r = self.send(images::request(&key, None));
            self.images.asked(key.clone(), r);
        }
        self.images.shown = Some(key);
    }

    /// Events that change nothing the view draws: tool notices and
    /// permission requests (the `ThreadUpdated` that comes with them carries
    /// what shows), and the streaming and transcripts of threads that aren't
    /// on screen. Every client gets the streaming of every thread.
    fn unseen(&self, ev: &ServerEvent) -> bool {
        let thread = match ev {
            ServerEvent::ToolEvent { .. } | ServerEvent::PermissionRequest { .. } => return true,
            ServerEvent::Delta { thread, .. }
            | ServerEvent::Streaming { thread, .. }
            | ServerEvent::MessageComplete { thread, .. }
            | ServerEvent::TurnComplete { thread, .. }
            | ServerEvent::Transcript { thread, .. }
            | ServerEvent::MessagesAppended { thread, .. }
            | ServerEvent::TranscriptTail { thread, .. } => thread,
            _ => return false,
        };
        !self.visible().any(|v| v == thread)
    }

    /// Subtle sound when a thread that isn't on screen finishes or needs
    /// input (SPEC §6.7; never the only cue, off in settings).
    fn cue_sound(&mut self, id: &str, kind: CueKind) {
        let on_screen = self.focused() == Some(id) || self.split_parent.as_deref() == Some(id);
        if on_screen || !self.model.sound() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.chime.play(match kind {
            CueKind::Finished => chime::Kind::Finished,
            CueKind::NeedsInput => chime::Kind::NeedsInput,
        });
        #[cfg(target_arch = "wasm32")]
        let _ = kind;
    }

    /// Composer submit: a new root, a branch's first question, or a message
    /// to the focused thread.
    pub fn submit(&mut self, tx: &mut Tx) {
        if self.send_after_dictation() {
            return;
        }
        self.close_comment();
        let text = comments::compose(&self.comments, &self.composer.text);
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }
        if !self.uploads.is_empty() {
            self.error = Some("Wait a moment: the attached files are still on their way.".into());
            return;
        }
        self.comments.clear();
        // Paths on the daemon's machine (this one, or uploads): it sends images
        // to the model as images and lists the other files after the text.
        let attachments = std::mem::take(&mut self.attachments);
        self.model_menu = false;
        self.agent_menu = false;
        if let Some(cwd) = self.new_root.take() {
            // None: the Settings defaults; "": Claude Code's, as picked.
            let model = self.new_model.take();
            let effort = self.new_effort.take();
            let permission = self.new_permission.take();
            let ultracode = std::mem::take(&mut self.new_ultracode);
            let picked = self.new_backend.take();
            let topic = self.new_topic.take();
            let backend = picked.clone().unwrap_or_else(|| {
                burrow_client::view::default_backend_for(&self.model, topic.as_deref(), &cwd)
                    .to_string()
            });
            let r = self.send(ClientMsg::NewSession {
                attachments: attachments.clone(),
                cwd: cwd.clone(),
                topic: topic.clone(),
                text: text.clone(),
                model: model.clone(),
                effort: effort.clone(),
                permission_mode: permission.clone(),
                ultracode: ultracode && burrow_client::view::is_claude(&backend),
                backend: Some(backend),
            });
            self.pending_nav.push((r, AfterAck::NewRoot));
            self.opening = Some(Opening {
                req: r,
                title: self.new_session_title(topic.as_deref()),
                prompt: text,
                attachments,
                quote: None,
                retry: Retry::NewRoot {
                    cwd,
                    topic,
                    model,
                    effort,
                    permission,
                    ultracode,
                    backend: picked,
                },
            });
        } else if self.branch.is_some() {
            let sw = self
                .branch
                .as_ref()
                .and_then(|b| self.switch_to_for(b.parent()))
                .cloned();
            let b = self.branch.take().unwrap();
            if sw.is_some() {
                self.switch_to = None;
            }
            let mut req = match &b {
                PendingBranch::Passage(sel) => {
                    selection::fork_request(&self.model, sel, Some(&text))
                }
                PendingBranch::Checkpoint { parent, at } => ClientMsg::Checkpoint {
                    attachments: Vec::new(),
                    parent: parent.clone(),
                    at: at.clone(),
                    text: text.clone(),
                    backend: None,
                    model: None,
                    effort: None,
                    permission_mode: None,
                    ultracode: false,
                },
            };
            if let ClientMsg::Fork {
                attachments: a,
                backend,
                model,
                effort,
                permission_mode,
                ultracode,
                ..
            }
            | ClientMsg::Checkpoint {
                attachments: a,
                backend,
                model,
                effort,
                permission_mode,
                ultracode,
                ..
            } = &mut req
            {
                *a = attachments.clone();
                if let Some(sw) = &sw {
                    *backend = Some(sw.backend.clone());
                    *model = sw.model.clone();
                    *effort = sw.effort.clone();
                    *permission_mode = sw.permission.clone();
                    *ultracode = sw.ultracode && sw.backend == burrow_protocol::backends::CLAUDE;
                }
            }
            let r = self.send(req);
            self.pending_nav.push((r, AfterAck::ForkSent));
            self.open_branch(r, b, sw, text, attachments);
        } else if let Some(sw) = self
            .focused()
            .and_then(|f| self.switch_to_for(f).cloned())
        {
            self.switch_to = None;
            let r = self.send(ClientMsg::ContinueOn {
                thread: sw.thread.clone(),
                backend: sw.backend.clone(),
                text: text.clone(),
                attachments: attachments.clone(),
                model: sw.model.clone(),
                effort: sw.effort.clone(),
                permission_mode: sw.permission.clone(),
                ultracode: sw.ultracode && sw.backend == burrow_protocol::backends::CLAUDE,
            });
            self.pending_nav.push((r, AfterAck::Switched));
            self.switching = Some((r, text, attachments, sw));
        } else if let Some(f) = self.focused().map(str::to_string) {
            // The prompt and its reply come at the end: the view goes there,
            // wherever it was (a highlight "Up" centred, say).
            tx.scroll_to_bottom(ui::scroll_key(&f));
            // A busy thread queues it, and shows it in its queue.
            let shown = self
                .model
                .thread(&f)
                .is_some_and(|t| !t.state.is_busy() && t.queued.is_empty());
            let req = self.send(ClientMsg::SendMessage {
                thread: f.clone(),
                text: text.clone(),
                attachments: attachments.clone(),
                refine: self.refining(&f),
            });
            if shown {
                self.sending.push(Sending {
                    req,
                    prompts: prompt_count(&self.model, &f),
                    thread: f,
                    text,
                    attachments,
                    acked: false,
                });
            }
        }
        self.composer.clear();
        self.composer_max = false;
    }

    /// Sends `text` to `thread` as if typed in its composer (a reply's
    /// question option), leaving the composer as it is.
    pub fn send_text(&mut self, thread: &str, text: String, tx: &mut Tx) {
        tx.scroll_to_bottom(ui::scroll_key(thread));
        let shown = self
            .model
            .thread(thread)
            .is_some_and(|t| !t.state.is_busy() && t.queued.is_empty());
        let req = self.send(ClientMsg::SendMessage {
            thread: thread.to_string(),
            text: text.clone(),
            attachments: Vec::new(),
            refine: false,
        });
        if shown {
            self.sending.push(Sending {
                req,
                prompts: prompt_count(&self.model, thread),
                thread: thread.to_string(),
                text,
                attachments: Vec::new(),
                acked: false,
            });
        }
    }

    /// Stop: interrupts the thread's turn. The daemon drops the messages
    /// queued behind it, so they come back into the composer, as in Claude
    /// Code, to be sent again or not.
    pub fn stop(&mut self, thread: &str) {
        let queued: Vec<QueuedMessage> = self
            .model
            .thread(thread)
            .map(|t| t.queued.clone())
            .unwrap_or_default();
        self.send(ClientMsg::Interrupt {
            thread: thread.to_string(),
        });
        if self.focused() == Some(thread) {
            self.restore_to_composer(&queued);
        }
    }

    /// Takes a queued message back into the composer, once the daemon has
    /// confirmed it wasn't sent yet.
    pub fn edit_queued(&mut self, thread: &str, q: QueuedMessage) {
        let r = self.send(ClientMsg::RemoveQueued {
            thread: thread.to_string(),
            id: q.id.clone(),
        });
        self.queued_edits.push((r, q));
    }

    /// Puts messages that weren't sent back in the composer, before what is
    /// being written there (they were written first), with their files.
    fn restore_to_composer(&mut self, queued: &[QueuedMessage]) {
        let texts: Vec<&str> = queued
            .iter()
            .map(|q| q.text.as_str())
            .filter(|t| !t.is_empty())
            .collect();
        if !texts.is_empty() {
            let mut all = texts.join("\n\n");
            let draft = self.composer.text.trim();
            if !draft.is_empty() {
                all.push_str("\n\n");
                all.push_str(draft);
            }
            self.composer = TextEdit::new(all);
        }
        self.add_attachments(queued.iter().flat_map(|q| q.attachments.iter().cloned()));
    }

    /// Adds files to the next message (each once), with their thumbnails.
    pub fn add_attachments(&mut self, paths: impl IntoIterator<Item = String>) {
        for p in paths {
            if !self.attachments.contains(&p) {
                self.images.attach(&p);
                self.attachments.push(p);
            }
        }
    }

    /// Branch button: open the pending branch (quote pinned, composer focused).
    pub fn start_branch(&mut self, tx: &mut Tx) {
        if let Some(sel) = self.selection.take() {
            self.branch = Some(PendingBranch::Passage(sel));
            tx.clear_text_selection();
            tx.focus("composer-input", false);
        }
    }

    /// "Branch from here": a checkpoint branch of the focused thread.
    pub fn start_checkpoint(&mut self, tx: &mut Tx) {
        if let Some(f) = self.focused().map(str::to_string) {
            self.branch = Some(PendingBranch::Checkpoint {
                parent: f,
                at: None,
            });
            self.selection = None;
            tx.focus("composer-input", false);
        }
    }

    /// The branch icon under a reply: a checkpoint branch of `thread` from
    /// the end of that reply's turn, even with later turns after it.
    pub fn start_reply_fork(&mut self, thread: &str, reply: &str, tx: &mut Tx) {
        self.branch = Some(PendingBranch::Checkpoint {
            parent: thread.to_string(),
            at: Some(reply.to_string()),
        });
        self.selection = None;
        tx.focus("composer-input", false);
    }

    /// Starts editing a sent message: its text goes into an inline editor.
    pub fn start_edit(&mut self, thread: &str, uuid: &str, tx: &mut Tx) {
        let text = self
            .model
            .transcript(thread)
            .and_then(|t| t.message(uuid))
            .map(|m| m.markdown.clone())
            .unwrap_or_default();
        self.editing = Some((thread.to_string(), uuid.to_string()));
        self.edit_text = TextEdit::new(text);
        tx.focus("edit-input", false);
    }

    /// Sends an edited message as a new branch from the turn before it (or
    /// a new session for a first prompt), the original staying as it was.
    pub fn submit_edit(&mut self, tx: &mut Tx) {
        let Some((thread, uuid)) = self.editing.take() else {
            return;
        };
        let text = self.edit_text.text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let title = match burrow_client::view::edit_target(&self.model, &thread, &uuid) {
            Some(burrow_client::view::EditTarget::NewRoot { cwd }) => {
                burrow_client::view::folder_name(&cwd).to_string()
            }
            _ => "New branch".to_string(),
        };
        let req = match burrow_client::view::edit_target(&self.model, &thread, &uuid) {
            Some(burrow_client::view::EditTarget::Checkpoint { parent, at }) => {
                ClientMsg::Checkpoint {
                    attachments: Vec::new(),
                    parent,
                    at: Some(at),
                    text: text.clone(),
                    backend: None,
                    model: None,
                    effort: None,
                    permission_mode: None,
                    ultracode: false,
                }
            }
            Some(burrow_client::view::EditTarget::NewRoot { cwd }) => {
                let t = self.model.thread(&thread);
                // The original's options ("": it had Claude Code's default,
                // whatever the Settings say now).
                ClientMsg::NewSession {
                    attachments: Vec::new(),
                    cwd,
                    topic: burrow_client::view::topic_of(&self.model, &thread)
                        .map(|t| t.id.clone()),
                    text: text.clone(),
                    model: Some(t.and_then(|t| t.model.clone()).unwrap_or_default()),
                    effort: Some(t.and_then(|t| t.effort.clone()).unwrap_or_default()),
                    permission_mode: t.and_then(|t| t.permission_mode.clone()),
                    ultracode: t.is_some_and(|t| t.ultracode),
                    backend: t.map(|t| t.backend.clone()),
                }
            }
            None => return,
        };
        let r = self.send(req);
        self.pending_nav.push((r, AfterAck::Edited));
        self.opening = Some(Opening {
            req: r,
            title,
            prompt: text,
            attachments: Vec::new(),
            quote: None,
            retry: Retry::Edit(thread, uuid),
        });
        self.edit_text.clear();
        let _ = tx;
    }

    /// A branch's first question was sent: unless "Return to parent after
    /// sending" keeps the parent on screen, the branch shows at once.
    fn open_branch(
        &mut self,
        req: u64,
        b: PendingBranch,
        sw: Option<SwitchTo>,
        prompt: String,
        attachments: Vec<String>,
    ) {
        if self.model.return_to_parent() {
            return;
        }
        let quote = match &b {
            PendingBranch::Passage(sel) => Some(sel.quote.clone()),
            PendingBranch::Checkpoint { .. } => None,
        };
        self.opening = Some(Opening {
            req,
            title: "New branch".into(),
            prompt,
            attachments,
            quote,
            retry: Retry::Branch(b, sw),
        });
    }

    /// Leaves the thread being started for another view: its Ack no longer
    /// navigates (the thread still shows in the left bar).
    fn drop_opening(&mut self) {
        if let Some(o) = self.opening.take() {
            self.pending_nav.retain(|(q, _)| *q != o.req);
        }
    }

    /// The thread being started was refused (or its answer lost): what was
    /// composed comes back, prompt included, with the reason above it.
    fn retry_opening(&mut self, error: String) {
        let Some(o) = self.opening.take() else {
            return;
        };
        self.pending_nav.retain(|(q, _)| *q != o.req);
        self.error = Some(error);
        self.add_attachments(o.attachments);
        match o.retry {
            Retry::NewRoot {
                cwd,
                topic,
                model,
                effort,
                permission,
                ultracode,
                backend,
            } => {
                self.new_root = Some(cwd);
                self.new_topic = topic;
                self.new_model = model;
                self.new_effort = effort;
                self.new_permission = permission;
                self.new_ultracode = ultracode;
                self.new_backend = backend;
                self.composer = TextEdit::new(o.prompt);
            }
            Retry::Branch(b, sw) => {
                self.branch = Some(b);
                self.switch_to = sw;
                // "Explain this" had no prompt of its own.
                if o.prompt != burrow_protocol::EXPLAIN_THIS {
                    self.composer = TextEdit::new(o.prompt);
                }
            }
            Retry::Edit(thread, uuid) => {
                self.editing = Some((thread, uuid));
                self.edit_text = TextEdit::new(o.prompt);
            }
        }
    }

    /// Marks a branch for its parent, or unmarks it.
    /// Makes checkpoint branch `child` its parent's main line, or gives the
    /// line back to the parent (SPEC §6.2d).
    pub fn set_main(&mut self, child: &str, on: bool) {
        self.send(ClientMsg::SetMain {
            thread: child.to_string(),
            on,
        });
    }

    pub fn toggle_marked(&mut self, child: &str) {
        let on = !self.model.thread(child).is_some_and(|t| t.marked);
        self.send(ClientMsg::SetMarked {
            thread: child.to_string(),
            on,
        });
    }

    /// Asks a branch for its conclusion.
    pub fn conclude(&mut self, child: &str) {
        self.send(ClientMsg::Conclude {
            thread: child.to_string(),
        });
    }

    /// Makes reply `uuid` the branch's conclusion.
    pub fn use_as_conclusion(&mut self, thread: &str, uuid: &str) {
        self.send(ClientMsg::SetConclusion {
            thread: thread.to_string(),
            message: uuid.to_string(),
        });
    }

    /// A message sent in `thread` now refines its conclusion: it has a
    /// current one, and the composer's chip saying so wasn't closed.
    pub fn refining(&self, thread: &str) -> bool {
        self.model
            .thread(thread)
            .and_then(|t| t.conclusion.as_ref())
            .is_some_and(|c| !c.stale && self.no_refine.get(thread) != Some(&c.message_uuid))
    }

    pub fn show_overlay(&mut self, o: Overlay) {
        if matches!(o, Overlay::NewSession | Overlay::Import) {
            self.send(ClientMsg::ListImportable);
        }
        if o == Overlay::Settings {
            self.send(ClientMsg::GetSettings);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if o == Overlay::Remote {
            self.host_list = hosts::known_hosts();
        }
        self.overlay = Some(o);
        self.drawer = false;
    }

    /// Whether the overview is on screen.
    pub fn overview_shows(&self) -> bool {
        self.focused().is_none()
            && self.new_root.is_none()
            && self.opening.is_none()
            && self.model.connected
            && self.model.threads().next().is_some()
    }

    /// Tells the daemon when the overview opens and closes: it writes the
    /// topics' statuses only while one shows.
    fn watch_statuses(&mut self) {
        let on = self.overview_shows();
        if on != self.watching && self.model.has_feature(features::TOPIC_STATUS) {
            self.watching = on;
            self.send(ClientMsg::WatchStatuses { on });
        }
    }

    /// Leaves the thread on screen for the overview, which shows whenever
    /// nothing else does.
    pub fn show_overview(&mut self) {
        self.switch_draft(String::new());
        self.nav.focus = None;
        self.new_root = None;
        self.drop_opening();
        self.selection = None;
        self.renaming = None;
        self.overlay = None;
        self.drawer = false;
        self.composer_max = false;
        self.pending_scroll = None;
        self.close_split();
    }

    /// "New session", or a topic's "+": composes it in the usual folder.
    pub fn begin_new_session(&mut self, topic: Option<TopicId>, tx: &mut Tx) {
        let cwd = self.model.setting(settings::DEFAULT_FOLDER).to_string();
        self.new_topic = topic;
        if cwd.is_empty() {
            // A daemon from before that setting.
            self.show_overlay(Overlay::NewSession);
        } else {
            self.begin_new_root(cwd, tx);
        }
    }

    /// The folder picker's choice: the session being composed moves there
    /// as it is, or a new one starts.
    pub fn pick_folder(&mut self, cwd: String, tx: &mut Tx) {
        let cwd = cwd.trim().to_string();
        if self.new_root.is_none() || cwd.is_empty() {
            return self.begin_new_root(cwd, tx);
        }
        self.draft_key = new_root_key(self.new_topic.as_deref(), &cwd);
        self.new_root = Some(cwd);
        self.overlay = None;
        tx.focus("composer-input", false);
    }

    /// The header of a session being started.
    pub fn new_session_title(&self, topic: Option<&str>) -> String {
        match topic.and_then(|id| self.model.topic(id)) {
            Some(t) => format!("New session in {}", t.name),
            None => "New session".into(),
        }
    }

    /// Asks for a topic's name (its own, to rename it).
    pub fn name_topic(&mut self, form: TopicForm, tx: &mut Tx) {
        let name = match &form {
            TopicForm::Rename(id) => self.model.topic(id).map(|t| t.name.clone()),
            TopicForm::New(_) => None,
        };
        self.topic_edit = TextEdit::new(name.unwrap_or_default());
        self.topic_form = form;
        self.thread_menu = None;
        self.show_overlay(Overlay::Topic);
        tx.focus("topic-name", false);
    }

    pub fn submit_topic(&mut self) {
        let name = self.topic_edit.text.trim().to_string();
        if name.is_empty() {
            return;
        }
        self.overlay = None;
        self.send(match self.topic_form.clone() {
            TopicForm::New(thread) => ClientMsg::CreateTopic {
                name,
                threads: thread.into_iter().collect(),
            },
            TopicForm::Rename(topic) => ClientMsg::RenameTopic { topic, name },
        });
    }

    /// Files a thread's tree under a topic, or under none.
    pub fn set_topic(&mut self, thread: &str, topic: Option<TopicId>) {
        self.thread_menu = None;
        self.send(ClientMsg::SetTopic {
            thread: thread.to_string(),
            topic,
        });
    }

    /// New session page: compose a first message in `cwd`.
    pub fn begin_new_root(&mut self, cwd: String, tx: &mut Tx) {
        let cwd = cwd.trim().to_string();
        if cwd.is_empty() {
            return;
        }
        self.overlay = None;
        self.switch_draft(new_root_key(self.new_topic.as_deref(), &cwd));
        self.branch = None;
        self.drawer = false;
        self.drop_opening();
        self.new_root = Some(cwd);
        // Fresh options: a cancelled session's choices don't carry over.
        self.new_model = None;
        self.new_effort = None;
        self.new_permission = None;
        self.new_ultracode = false;
        self.new_backend = None;
        tx.focus("composer-input", false);
    }

    /// The agent the new root session being composed runs on.
    pub fn new_session_backend(&self) -> String {
        use burrow_client::view;
        self.new_backend.clone().unwrap_or_else(|| {
            match &self.new_root {
                Some(cwd) => view::default_backend_for(&self.model, self.new_topic.as_deref(), cwd),
                None => view::default_backend(&self.model),
            }
            .to_string()
        })
    }

    /// The agents `thread`'s next message may go to, its own first: those
    /// offered here, and for a work session only those cleared for work.
    /// Empty while a turn runs, before it has a session, or when the
    /// daemon can't switch.
    pub fn switch_choices(&self, thread: &str) -> Vec<&'static str> {
        use burrow_protocol::features;
        let Some(th) = self.model.thread(thread) else {
            return Vec::new();
        };
        let branching = self.branch.as_ref().is_some_and(|b| b.parent() == thread);
        if !self.model.has_feature(features::CONTINUE_ON)
            || th.session_id.is_empty()
            || (!branching && th.state.is_busy())
        {
            return Vec::new();
        }
        let offered = burrow_client::view::offered_backends(&self.model);
        let own = offered.iter().copied().filter(|b| *b == th.backend);
        let others = offered
            .iter()
            .copied()
            .filter(|b| *b != th.backend)
            .filter(|b| !th.work || self.model.has_feature(&features::cleared(b)));
        let v: Vec<_> = own.chain(others).collect();
        if v.len() > 1 { v } else { Vec::new() }
    }

    /// The pending switch for `thread`, if one is picked and still allowed.
    pub fn switch_to_for(&self, thread: &str) -> Option<&SwitchTo> {
        let sw = self.switch_to.as_ref()?;
        (sw.thread == thread && self.switch_choices(thread).contains(&sw.backend.as_str()))
            .then_some(sw)
    }

    /// The other agent `thread`'s next message goes to, if one is picked
    /// and still allowed.
    pub fn switch_target(&self, thread: &str) -> Option<&str> {
        self.switch_to_for(thread).map(|sw| sw.backend.as_str())
    }

    /// Picks the agent for `thread`'s next message (or pending branch) from
    /// its composer's agent list; its own agent drops the switch.
    pub fn pick_switch(&mut self, thread: &str, backend: &str) {
        self.agent_menu = false;
        let own = self
            .model
            .thread(thread)
            .is_some_and(|t| t.backend == backend);
        if own {
            self.switch_to = None;
            return;
        }
        if self
            .switch_to
            .as_ref()
            .is_some_and(|sw| sw.thread == thread && sw.backend == backend)
        {
            return;
        }
        self.switch_to = Some(SwitchTo {
            thread: thread.to_string(),
            backend: backend.to_string(),
            model: None,
            effort: None,
            permission: None,
            ultracode: false,
        });
    }

    /// The agent picked from a new session's agent list. Their models
    /// differ, so a model picked for another is dropped; the list closes.
    pub fn set_new_backend(&mut self, backend: &str) {
        self.agent_menu = false;
        if self.new_session_backend() == backend {
            return;
        }
        self.new_backend = Some(backend.to_string());
        self.new_model = None;
        // Each agent has its own modes.
        self.new_permission = None;
        self.new_ultracode = false;
    }

    /// The thread whose model, effort and ultracode the composer shows and
    /// changes: the focused one, or a pending branch's parent (the branch
    /// inherits them; in a split it may not be the focused thread).
    pub fn options_thread(&self) -> Option<&str> {
        self.branch
            .as_ref()
            .map(PendingBranch::parent)
            .or_else(|| self.focused())
    }

    /// Archives a thread (with its branches, for a root) or restores it.
    /// Moves a session's whole tree to work or hobby (from a work window,
    /// docs/PROFILES.md).
    pub fn set_work(&mut self, thread: &str, work: bool) {
        self.send(ClientMsg::SetWork {
            thread: thread.to_string(),
            work,
        });
    }

    pub fn set_archived(&mut self, thread: &str, archived: bool) {
        self.send(ClientMsg::SetArchived {
            thread: thread.to_string(),
            archived,
        });
    }

    /// The user says `thread` no longer waits on them (the overview's
    /// Waiting on you).
    pub fn dismiss_waiting(&mut self, thread: &str) {
        self.send(ClientMsg::DismissWaiting {
            thread: thread.to_string(),
        });
    }

    /// Pins a thread in the left bar, or unpins it.
    pub fn set_todo(&mut self, thread: &str, todo: bool) {
        self.send(ClientMsg::SetTodo {
            thread: thread.to_string(),
            todo,
        });
    }

    /// Up, archiving the branch being left: its highlight in the parent
    /// goes grey (a to-do ticked off).
    pub fn up_and_archive(&mut self, tx: &mut Tx) {
        let Some(child) = self.focused().map(str::to_string) else {
            return;
        };
        self.set_archived(&child, true);
        self.go_up(tx);
    }

    /// Up: a branch's parent at the highlight, a session's overview.
    pub fn go_up(&mut self, tx: &mut Tx) {
        if let Some(target) = self.nav.up(&self.model) {
            self.go(target, tx);
        } else if self.focused().is_some() {
            self.show_overview();
        }
    }

    /// Marks the branch for its parent and archives it: its conclusion
    /// still counts there (docs/CONCLUSIONS.md).
    pub fn mark_and_archive(&mut self, child: &str, tx: &mut Tx) {
        self.send(ClientMsg::SetMarked {
            thread: child.to_string(),
            on: true,
        });
        self.set_archived(child, true);
        if self.focused() == Some(child) {
            self.go_up(tx);
        }
    }

    /// Ultracode pill: flips the mode of the composer's thread (the daemon
    /// echoes `ThreadUpdated`), of a pending agent switch, or of the new
    /// session being composed.
    pub fn toggle_ultracode(&mut self) {
        if self.new_root.is_some() {
            self.new_ultracode = !self.new_ultracode;
        } else if let Some(f) = self.options_thread().map(str::to_string) {
            if self.switch_to_for(&f).is_some() {
                if let Some(sw) = self.switch_to.as_mut() {
                    sw.ultracode = !sw.ultracode;
                }
            } else if let Some(t) = self.model.thread(&f) {
                let msg = ClientMsg::SetUltracode {
                    thread: t.id.clone(),
                    on: !t.ultracode,
                };
                self.send(msg);
            }
        }
    }

    /// Adds files (picked or dropped) to the next message, once each, as
    /// absolute paths: Claude reads them with its own tools on this machine.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn attach_files(&mut self, paths: impl IntoIterator<Item = std::path::PathBuf>) {
        // The daemon is elsewhere: it gets copies.
        if self.is_remote() {
            return self.upload_files(paths);
        }
        self.add_attachments(
            paths
                .into_iter()
                .map(|p| std::path::absolute(&p).unwrap_or(p).display().to_string()),
        );
    }

    /// A pasted image (a screenshot), attached as if picked (see `uploads`).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn attach_pasted_image(&mut self, png: &[u8]) {
        if self.is_remote() {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            return self.upload_bytes(format!("pasted-{}.png", ms % 100_000), png.to_vec());
        }
        let saved = uploads::data_dir()
            .ok_or_else(|| "no data folder".to_string())
            .and_then(|dir| {
                uploads::save_png(&dir.join("uploads"), png, std::time::SystemTime::now())
                    .map_err(|e| e.to_string())
            });
        match saved {
            Ok(path) => self.attach_files([path]),
            Err(e) => self.error = Some(format!("Couldn't attach the pasted image: {e}")),
        }
    }

    /// Threads whose conversation is on screen.
    fn visible(&self) -> impl Iterator<Item = &str> {
        self.focused()
            .into_iter()
            .chain(self.split_parent.as_deref())
            .chain(self.earlier.iter().map(String::as_str))
    }
}

/// The draft key of a new session being written in `cwd` for `topic`.
fn new_root_key(topic: Option<&str>, cwd: &str) -> String {
    format!("new:{}:{cwd}", topic.unwrap_or_default())
}

/// Opens the overview, its search ready to type in (Ctrl+Shift+O).
const OVERVIEW: rune::Chord = rune::Chord::new(rune::ChordKey::Char('o'))
    .with(rune::ChordMod::Primary)
    .with(rune::ChordMod::Shift);

/// [`OVERVIEW`], for the window's `on_key` and the root's key preview.
pub(crate) fn overview_key(s: &mut State, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
    let hit = OVERVIEW.matches(ev);
    if hit {
        s.show_overview();
        tx.focus(ui::overview::SEARCH, false);
    }
    hit
}

fn scroll_to(tx: &mut Tx, thread: &str, highlight: Option<&str>) {
    match highlight {
        Some(child) => tx.scroll_center(ui::highlight_key(child)),
        None => tx.scroll_to_bottom(ui::scroll_key(thread)),
    }
}

#[derive(Debug, Clone, Copy)]
enum CueKind {
    Finished,
    NeedsInput,
}

fn c_kind(model: &Model, id: &str) -> CueKind {
    match model.thread(id).map(|t| t.state) {
        Some(ThreadState::NeedsInput) => CueKind::NeedsInput,
        _ => CueKind::Finished,
    }
}

/// Animation clock: pulses running highlights, ends flashes and ticks the
/// dictation timer. Runs only while something on screen is animating.
fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    let mut changed = s.tick_dictation(now, tx);
    #[cfg(target_arch = "wasm32")]
    let mut changed = false;
    s.watch_statuses();
    #[cfg(feature = "canvas")]
    burrow_canvas::sync(s, &map::HOOKS);
    #[cfg(feature = "navigator")]
    burrow_navigator::sync(s, &navigator::HOOKS);
    // Equations that finished rendering draw their messages again.
    changed |= s.math.changed();
    if let Some((_, at)) = &s.flash {
        let age = rune::time::now().duration_since(*at);
        if age >= FLASH {
            s.flash = None;
            changed = true;
        } else {
            tx.wake_after(FLASH - age);
        }
    }
    // Running background tasks count their seconds.
    let ticking = s
        .focused()
        .and_then(|f| s.model.thread(f))
        .is_some_and(|t| t.tasks.iter().any(|t| t.is_running()));
    if ticking {
        let now = rune::time::system_now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if now / 1000 != s.task_second {
            s.task_second = now / 1000;
            changed = true;
        }
        tx.wake_after(Duration::from_millis((1000 - now % 1000) as u64));
    }
    let running = s
        .visible()
        .any(|v| s.model.children(v).any(|c| c.state == ThreadState::Running));
    if running {
        // Stepped: the view is built again only when the step changes, not
        // on every frame something else animates.
        let x = (now / PULSE_PERIOD).fract() * PULSE_STEPS;
        let step = (x.floor() / PULSE_STEPS) as f32;
        if step != s.pulse {
            s.pulse = step;
            changed = true;
        }
        let next = (1.0 - x.fract()) * PULSE_PERIOD / PULSE_STEPS;
        tx.wake_after(Duration::from_secs_f64(next.max(0.005)));
    }
    changed
}

/// The running-highlight pulse: its period (seconds) and steps per period.
const PULSE_PERIOD: f64 = 1.6;
const PULSE_STEPS: f64 = 12.0;

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    ui::root(s, cx)
}

fn demo_scene(s: &mut State) {
    demo::load(s);
}

fn demo_overview_scene(s: &mut State) {
    demo::load(s);
    demo::load_topics(s);
    // Two that wait on the user.
    for (id, why) in [("h1", "answer three questions about the layout"), ("v2", "")] {
        if let Some(mut t) = s.model.thread(id).cloned() {
            t.waiting = (!why.is_empty()).then(|| why.into());
            if why.is_empty() {
                t.state = burrow_protocol::ThreadState::NeedsInput;
            }
            s.model.apply_event(&ServerEvent::ThreadUpdated { thread: t });
        }
    }
    s.show_overview();
}

/// A Codex turn's tool steps unfolded: long piped commands, a heredoc,
/// an apply_patch on a file under the session's folder.
fn demo_tools_scene(s: &mut State) {
    demo::load(s);
    let mut t = s.model.thread("root").expect("a demo thread").clone();
    t.cwd = "/home/me/projects".into();
    s.model
        .apply_event(&ServerEvent::ThreadUpdated { thread: t });
    let mut msgs = demo::messages();
    let base = msgs[1].clone();
    let call = |n: usize, name: &str, md: &str, detail: Option<&str>, files: &[&str]| {
        let mut m = base.clone();
        m.uuid = format!("m-tool{n}");
        m.markdown = md.into();
        m.kind = MessageKind::ToolUse {
            tool_use_id: format!("tu{n}"),
            name: name.into(),
            detail: detail.map(str::to_string),
            files: files.iter().map(|f| f.to_string()).collect(),
            line: None,
        };
        m
    };
    let result = |n: usize, md: &str, line: Option<u32>| {
        let mut m = base.clone();
        m.uuid = format!("m-res{n}");
        m.role = burrow_protocol::Role::User;
        m.markdown = md.into();
        m.kind = MessageKind::ToolResult {
            tool_use_id: format!("tu{n}"),
            is_error: false,
            line,
        };
        m
    };
    let c1 = "curl -fsS --max-time 8 'https://pypi.org/pypi/sdk-widget/json' | python3 -c 'import json,sys; j=json.load(sys.stdin); print(j[\"info\"][\"version\"]); print(next(x[\"url\"] for x in j[\"urls\"] if x[\"filename\"].endswith(\".whl\")))'";
    let c3 = "curl -fsS --max-time 10 -o /tmp/sdk-widget-0.0.12.whl 'https://files.pythonhosted.org/packages/13/79/405ac1c18916de6090a07e3aefe950a789379a8fc7318ab9ab7ebed70830/sdk_widget-0.0.12-py3-none-any.whl' && python3 - <<'PY'\nimport re,zipfile\nz=zipfile.ZipFile('/tmp/sdk-widget-0.0.12.whl')\nfor n in z.namelist():\n  if n.endswith('.py') and ('api' in n or 'client' in n or 'runner' in n):\n    source=z.read(n).decode()\n    print(n, len(source))\nPY";
    let readme = "/home/me/projects/widget-handoff/README.md";
    let steps = vec![
        call(
            1,
            "shell",
            &format!("shell: {}", c1.lines().next().unwrap()),
            Some(c1),
            &[],
        ),
        result(
            1,
            "0.0.12 https://files.pythonhosted.org/packages/13/79/405ac1c18916de6090a07e3aefe950a789379a8fc7318ab9ab7ebed70830/sdk_widget-0.0.12-py3-none-any.whl",
            None,
        ),
        call(
            2,
            "apply_patch",
            &format!("apply_patch: {readme}"),
            None,
            &[readme],
        ),
        result(
            2,
            "Success. Updated the following files: M widget-handoff/README.md",
            Some(64),
        ),
        call(
            3,
            "shell",
            &format!("shell: {}", c3.lines().next().unwrap()),
            Some(c3),
            &[],
        ),
        result(3, "sdk_widget/api.py 5120 sdk_widget/client.py 2048", None),
        call(
            4,
            "shell",
            "shell: rg -n \"def run\" widget-handoff",
            None,
            &[],
        ),
        result(4, "widget-handoff/run.py:12: def run(cfg):", None),
    ];
    msgs.splice(1..1, steps);
    s.model.apply_event(&ServerEvent::Transcript {
        thread: "root".into(),
        messages: msgs,
    });
    s.open_activity.insert("m-tool1".into());
}

/// The agent in a worktree, the editor button's menu open, and an edit
/// step unfolded.
fn demo_editor_scene(s: &mut State) {
    demo::load(s);
    s.editors = editor::Editors::with(&|b| ["code", "zeditor", "kate"].contains(&b), None);
    let wt = "/home/me/projects/burrow/.claude/worktrees/open-in-editor";
    let file = |f: &str| format!("{wt}/{f}");
    let mut t = s.model.thread("root").expect("a demo thread").clone();
    t.workspace = Some(burrow_protocol::Workspace {
        folder: wt.into(),
        main: Some("/home/me/projects/burrow".into()),
        others: vec!["/home/me/projects/rune".into()],
        files: vec![
            file("crates/burrow-ui/src/editor.rs"),
            file("crates/burrow-ui/src/ui/menu.rs"),
            file("README.md"),
        ],
    });
    s.model
        .apply_event(&ServerEvent::ThreadUpdated { thread: t });
    let mut msgs = demo::messages();
    let mut call = msgs[1].clone();
    call.uuid = "m-edit".into();
    call.markdown = format!("Edit: {}", file("crates/burrow-ui/src/editor.rs"));
    call.kind = MessageKind::ToolUse {
        tool_use_id: "tu".into(),
        name: "Edit".into(),
        detail: None,
        files: vec![file("crates/burrow-ui/src/editor.rs")],
        line: None,
    };
    let mut result = call.clone();
    result.uuid = "m-edited".into();
    result.markdown = "The file has been updated.".into();
    result.kind = MessageKind::ToolResult {
        tool_use_id: "tu".into(),
        is_error: false,
        line: Some(118),
    };
    msgs.splice(1..1, [call, result]);
    s.model.apply_event(&ServerEvent::Transcript {
        thread: "root".into(),
        messages: msgs,
    });
    s.open_activity.insert("m-edit".into());
    s.thread_menu = Some(ThreadMenu {
        thread: "root".into(),
        at: (0.0, 0.0),
        kind: MenuKind::Editor,
    });
}

/// Two comments on the demo reply, the second one's popover open.
fn demo_comments_scene(s: &mut State) {
    demo::load(s);
    let mut add = |needle: &str, remark: &str| {
        let start = demo::REPLY.find(needle).expect("in the reply");
        s.next_comment += 1;
        s.comments.push(comments::Comment {
            id: s.next_comment,
            at: Some(comments::CommentAt {
                thread: "root".into(),
                message: "m-reply".into(),
                range: start..start + needle.len(),
            }),
            quote: needle.into(),
            remark: remark.into(),
        });
    };
    add(
        "correct but untested for running turns",
        "Which test would catch this?",
    );
    add("the parser deserves a second look", "");
    s.comment_edit = Some(comments::CommentEdit {
        id: 2,
        text: TextEdit::new("Look at the error path too"),
        fresh: false,
        done_after_words: false,
    });
    s.composer = TextEdit::new("Thanks, a few remarks:");
}

fn demo_split_scene(s: &mut State) {
    demo::load(s);
    s.model.apply_event(&ServerEvent::Transcript {
        thread: "c-done".into(),
        messages: demo::branch_messages(),
    });
    s.nav.focus = Some("c-done".into());
    s.split_parent = Some("root".into());
    s.opened = vec!["c-done".into(), "root".into()];
}

/// A branch waiting on a permission, its whole command unfolded.
fn demo_permission_scene(s: &mut State) {
    demo::load(s);
    s.nav.focus = Some("c-needs".into());
    s.open_permission = Some("perm-1".into());
}

/// A new branch sent and not answered yet (see [`Opening`]).
fn demo_opening_scene(s: &mut State) {
    demo::load(s);
    s.opening = Some(Opening {
        req: 1,
        title: "New branch".into(),
        prompt: "Why does the parser keep the old buffer around?".into(),
        attachments: Vec::new(),
        quote: Some("the parser keeps its buffer between calls".into()),
        retry: Retry::Branch(
            PendingBranch::Checkpoint {
                parent: "root".into(),
                at: None,
            },
            None,
        ),
    });
}

/// Marked branches: one concluded, one writing its conclusion.
fn demo_marked_scene(s: &mut State) {
    demo::load(s);
    for (id, concluded) in [("c-done", true), ("c-running", false)] {
        let Some(mut t) = s.model.thread(id).cloned() else {
            continue;
        };
        t.marked = true;
        if concluded {
            t.conclusion = Some(burrow_protocol::Conclusion {
                message_uuid: "x".into(),
                text: "It keeps the buffer to reuse its allocation; safe to drop.".into(),
                at: 0,
                stale: false,
            });
        } else {
            t.concluding = Some(burrow_protocol::Concluding::Writing);
        }
        s.model
            .apply_event(&ServerEvent::ThreadUpdated { thread: t });
    }
}

/// A marked branch open beside its parent, its last reply the conclusion.
fn demo_concluded_scene(s: &mut State) {
    demo_marked_scene(s);
    let messages = demo::branch_messages();
    if let (Some(mut t), Some(last)) = (
        s.model.thread("c-done").cloned(),
        messages
            .iter()
            .rev()
            .find(|m| m.role == burrow_protocol::Role::Assistant),
    ) {
        if let Some(c) = t.conclusion.as_mut() {
            c.message_uuid = last.uuid.clone();
        }
        s.model
            .apply_event(&ServerEvent::ThreadUpdated { thread: t });
    }
    s.model.apply_event(&ServerEvent::Transcript {
        thread: "c-done".into(),
        messages,
    });
    s.nav.focus = Some("c-done".into());
    s.opened = vec!["c-done".into()];
}

/// A new session with every agent on, its agent pill's list open.
fn demo_agents_scene(s: &mut State) {
    demo::load(s);
    for f in [
        burrow_protocol::features::COPILOT,
        burrow_protocol::features::CODEX,
        burrow_protocol::features::ANTIGRAVITY,
    ] {
        s.model.features.push(f.into());
    }
    demo::load_opencode(s);
    s.nav.focus = None;
    s.new_root = Some("/home/you/burrow".into());
    s.agent_menu = true;
}

/// A new OpenCode session's model picker, OpenRouter's models open.
fn demo_opencode_models_scene(s: &mut State) {
    demo_agents_scene(s);
    s.agent_menu = false;
    s.new_backend = Some(burrow_protocol::backends::OPENCODE.into());
    s.new_model = Some("openrouter/deepseek/deepseek-v4-pro".into());
    s.model_menu = true;
    s.model_provider = Some("OpenRouter".into());
}

/// The same picker, searching.
fn demo_opencode_search_scene(s: &mut State) {
    demo_opencode_models_scene(s);
    s.model_provider = None;
    s.model_filter = TextEdit::new("claude free");
}

/// The Settings page, with the Copilot, Codex, Antigravity and OpenCode
/// backends on (all of their settings).
fn demo_settings_scene(s: &mut State) {
    demo::load(s);
    demo::load_opencode(s);
    s.model
        .features
        .push(burrow_protocol::features::COPILOT.into());
    s.model
        .features
        .push(burrow_protocol::features::CODEX.into());
    s.model
        .features
        .push(burrow_protocol::features::ANTIGRAVITY.into());
    // As the daemon sends them.
    burrow_protocol::settings::normalize(&mut s.model.settings);
    s.overlay = Some(Overlay::Settings);
}

/// A prompt with an image, and an image attached in the composer (the
/// repository's screenshot, as on disk).
fn demo_images_scene(s: &mut State) {
    demo::load(s);
    let shot = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/screenshots/v1-demo-dark.png"
    );
    let Ok(bytes) = std::fs::read(shot) else {
        return;
    };
    let mut m = demo::messages()[0].clone();
    m.uuid = "m-pic".into();
    m.markdown = "Why does the right bar overlap here?".into();
    m.images = vec![burrow_protocol::ImageRef {
        media_type: "image/png".into(),
    }];
    s.model.apply_event(&ServerEvent::MessagesAppended {
        thread: "root".into(),
        messages: vec![m],
    });
    s.images.insert(
        ("root".into(), "m-pic".into(), images::Pic::Index(0), false),
        bytes,
    );
    s.add_attachments([std::path::absolute(shot)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| shot.into())]);
    s.pending_scroll = Some(("root".into(), None));
}

/// Background tasks of the open thread: a workflow and a command running,
/// an agent done and one failed.
fn demo_tasks_scene(s: &mut State) {
    demo::load(s);
    let Some(mut t) = s.model.thread("root").cloned() else {
        return;
    };
    t.tasks = demo::tasks(
        rune::time::system_now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    );
    s.model
        .apply_event(&ServerEvent::ThreadUpdated { thread: t });
}

/// The root's context window 76 % full: the composer's ring in amber.
fn demo_context_scene(s: &mut State) {
    demo::load(s);
    let Some(mut t) = s.model.thread("root").cloned() else {
        return;
    };
    t.context = Some(burrow_protocol::ContextUsage {
        used: 152_000,
        window: Some(200_000),
    });
    s.model
        .apply_event(&ServerEvent::ThreadUpdated { thread: t });
}

/// The plan panel above the composer, unfolded, beside the background
/// tasks, while the demo thread runs.
fn demo_plan_scene(s: &mut State) {
    demo_tasks_scene(s);
    let Some(mut t) = s.model.thread("root").cloned() else {
        return;
    };
    t.plan = demo::plan();
    t.state = ThreadState::Running;
    s.plan_open.insert(t.id.clone(), true);
    s.model
        .apply_event(&ServerEvent::ThreadUpdated { thread: t });
}

/// A subagent's trace opened from the tasks panel.
fn demo_trace_scene(s: &mut State) {
    demo_tasks_scene(s);
    s.model
        .features
        .push(burrow_protocol::features::TASK_TRACE.into());
    s.trace = Some(("root".into(), "a1".into()));
    s.model.apply_event(&ServerEvent::Trace {
        thread: "root".into(),
        task: "a1".into(),
        from: 0,
        messages: demo::trace_messages(),
    });
}

/// The composer while dictating (native; elsewhere the plain demo).
fn demo_dictation_scene(s: &mut State) {
    demo::load(s);
    #[cfg(not(target_arch = "wasm32"))]
    dictation::demo(s);
}

/// The Remote overlay, over a window on a host whose report came in.
fn demo_remote_scene(s: &mut State) {
    demo::load(s);
    s.remote = Some(hosts::demo());
    s.host_list = vec!["gpu-box".into(), "loginnode".into(), "beast".into()];
    s.overlay = Some(Overlay::Remote);
}

/// A window on a host, not connected yet: what it's doing, and its agents.
fn demo_remote_connecting_scene(s: &mut State) {
    let mut r = hosts::demo();
    r.note = "Installing burrowd on gpu-box (x86_64)…".into();
    s.remote = Some(r);
}

/// Startup work kept out of `State::default`, so headless tests start
/// without it: finding a recorder for dictation (unless a scene set one).
fn setup(s: &mut State, wake: rune::Waker) {
    s.math.set_waker(wake.clone());
    s.images.set_waker(wake);
    #[cfg(not(target_arch = "wasm32"))]
    if s.recorder.is_none() {
        s.recorder = dictation::Recorder::detect();
    }
}

pub fn spec() -> AppSpec<State> {
    AppSpec {
        scenes: &[
            ("demo", demo_scene),
            ("demo-overview", demo_overview_scene),
            ("demo-split", demo_split_scene),
            ("demo-permission", demo_permission_scene),
            ("demo-dictation", demo_dictation_scene),
            ("demo-comments", demo_comments_scene),
            ("demo-opening", demo_opening_scene),
            ("demo-marked", demo_marked_scene),
            ("demo-concluded", demo_concluded_scene),
            ("demo-settings", demo_settings_scene),
            ("demo-agents", demo_agents_scene),
            ("demo-opencode-models", demo_opencode_models_scene),
            ("demo-opencode-search", demo_opencode_search_scene),
            ("demo-editor", demo_editor_scene),
            ("demo-tools", demo_tools_scene),
            ("demo-tasks", demo_tasks_scene),
            ("demo-context", demo_context_scene),
            ("demo-plan", demo_plan_scene),
            ("demo-trace", demo_trace_scene),
            ("demo-images", demo_images_scene),
            ("demo-remote", demo_remote_scene),
            ("demo-remote-connecting", demo_remote_connecting_scene),
        ],
        setup: Some(setup),
        poll: Some(poll),
        #[cfg(not(target_arch = "wasm32"))]
        on_key: Some(|s, ev, tx| {
            dictation::on_key(s, ev, tx) || editor::on_key(s, ev, tx) || overview_key(s, ev, tx)
        }),
        min_size: Some((360.0, 480.0)),
        families: ("Noto Sans, Inter", "ui-monospace"),
        ..AppSpec::new("Burrow", (1280.0, 800.0), State::default, view)
    }
}

/// Web entry point (WASM): connects to the daemon that served the page.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    let app = rune::App::new(spec());
    web::connect(app.handle());
    app.run();
}

/// `text` as a Markdown blockquote: every line behind `> `.
pub fn quote_block(text: &str) -> String {
    text.trim()
        .lines()
        .map(|l| match l.trim_end() {
            "" => ">".to_string(),
            l => format!("> {l}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
