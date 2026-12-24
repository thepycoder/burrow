//! The navigator (docs/NAVIGATOR.md): an agent that keeps a graph of what
//! the user is trying to get done (goals, the steps under them, what blocks
//! them) across sessions and branches, shown in its own window.
//!
//! The navigator runs as a Burrow thread of its own whose working folder is
//! [`CWD_NAME`] in the daemon's data folder. That thread is hidden from
//! everything else: lists, snapshots, the waiting judge, gists, filing and
//! the MCP tools. Its window gets [`NavigatorState`] instead.

use serde::{Deserialize, Serialize};

use crate::ThreadId;

/// The navigator threads' working folder's name (inside the data folder).
pub const CWD_NAME: &str = ".burrow-navigator";

/// Whether a thread with this working folder is a navigator's.
pub fn is_navigator_cwd(cwd: &str) -> bool {
    std::path::Path::new(cwd)
        .file_name()
        .is_some_and(|n| n == CWD_NAME)
}

/// Settings: the agent and model new navigator sessions run on, per side.
/// Empty: Claude, with its strongest model ([`DEFAULT_MODEL`]).
pub const BACKEND_SETTING: &str = "navigator_backend";
pub const MODEL_SETTING: &str = "navigator_model";
pub const WORK_BACKEND_SETTING: &str = "navigator_work_backend";
pub const WORK_MODEL_SETTING: &str = "navigator_work_model";
/// The model when none is set and the navigator runs on Claude.
pub const DEFAULT_MODEL: &str = "opus";

/// One node of the graph. The navigator decides what they are; the window
/// only styles them by [`NodeKind`] and [`NodeState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavNode {
    /// The navigator's own id, stable across updates ("g-rocky", "s3").
    pub id: String,
    #[serde(default)]
    pub parent: Option<String>,
    pub title: String,
    #[serde(default)]
    pub kind: NodeKind,
    #[serde(default)]
    pub state: NodeState,
    /// A line or two more, when the title isn't enough.
    #[serde(default)]
    pub note: Option<String>,
    /// The threads (sessions or branches) working on it, the main one first.
    #[serde(default)]
    pub threads: Vec<ThreadId>,
    /// A suggestion shown on this node ("SSH works now: back to fix 2?").
    #[serde(default)]
    pub suggest: Option<String>,
    /// Among its siblings; lower first, then by when it was made.
    #[serde(default)]
    pub order: i64,
    /// Unix milliseconds.
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// Something the user wants solved.
    Goal,
    /// A part of getting there.
    #[default]
    Step,
    /// What stands in the way of its parent.
    Blocker,
    /// A question or decision that is the user's.
    Question,
    /// A finding or remark.
    Note,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    /// To do, nobody on it.
    #[default]
    Open,
    /// Being worked on now.
    Active,
    /// Waiting for something below it or outside.
    Blocked,
    /// Waiting for the user.
    Waiting,
    Done,
    /// Put aside for later.
    Parked,
    /// Tried and abandoned.
    Dropped,
}

/// Something the navigator changed outside its graph, which can be undone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavLogEntry {
    pub id: i64,
    /// Unix milliseconds.
    pub at: i64,
    /// "Filed “SSH access” under Rocky PC".
    pub text: String,
    /// Undone already.
    #[serde(default)]
    pub undone: bool,
}

/// One message of the conversation with the navigator, as its window shows
/// it: what the user said (without the updates Burrow attached) and its
/// replies (without the changes block).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavChat {
    /// "user" or "navigator".
    pub from: String,
    pub text: String,
    pub at: i64,
}

/// A recent session the user may put in the navigator's scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavCandidate {
    /// The tree's root.
    pub thread: ThreadId,
    pub title: String,
    #[serde(default)]
    pub topic: Option<String>,
    pub updated_at: i64,
}

/// Everything a navigator window shows, for one side.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NavigatorState {
    pub work: bool,
    pub nodes: Vec<NavNode>,
    /// Latest first.
    pub log: Vec<NavLogEntry>,
    /// The trees (roots) it looks at; empty: not chosen yet.
    pub scope: Vec<ThreadId>,
    /// Sessions of the last 14 days to choose the scope from, latest first.
    pub candidates: Vec<NavCandidate>,
    /// Today's conversation, oldest first.
    pub chat: Vec<NavChat>,
    /// A turn runs.
    pub busy: bool,
    /// What it is doing, while busy ("reading Rocky PC…").
    #[serde(default)]
    pub activity: Option<String>,
    /// The last turn failed, with this.
    #[serde(default)]
    pub error: Option<String>,
    /// When the last update was sent (Unix ms).
    #[serde(default)]
    pub updated_at: Option<i64>,
    /// Threads in scope that changed since then.
    pub changed: u32,
    /// The agent and model it runs on ("Claude · opus").
    #[serde(default)]
    pub agent: String,
}

/// What a navigator window asks of the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum NavRequest {
    /// Look at everything that changed since the last update.
    Update,
    /// A message from the user (the changes since the last update go with it).
    Say { text: String },
    /// Place this one thread in the graph.
    Place { thread: ThreadId },
    /// The trees (roots) it looks at.
    SetScope { trees: Vec<ThreadId> },
    /// Undo one of its changes ([`NavLogEntry::id`]).
    Undo { entry: i64 },
    /// Stop the turn that runs.
    Stop,
}

impl crate::Thread {
    /// A navigator's own thread, which nothing but its window shows.
    pub fn is_navigator(&self) -> bool {
        is_navigator_cwd(&self.cwd)
    }
}
