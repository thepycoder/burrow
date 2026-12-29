//! Burrow's navigator window (docs/NAVIGATOR.md): beside a Burrow window,
//! the graph of what the user is trying to get done (goals, the steps
//! under them, what blocks them) that an agent, the navigator, keeps across
//! sessions and branches. On top, the path from its goal down to the thread
//! the Burrow window shows; then the outline; at the bottom, the navigator's
//! last reply and a box to talk to it.
//!
//! The app embeds it as it does the map: [`attach`] when it builds the app,
//! [`sync`] from its `poll`, [`toggle`] from a button, and the [`Hooks`] it
//! hands over. The window reads the app's [`Model`] only on the app's side,
//! into a [`Feed`] it sends over when something changed.

pub mod graph;
pub mod sample;
mod view;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use burrow_client::Model;
use burrow_protocol::navigator::{NavRequest, NavigatorState};
use burrow_protocol::{ClientMsg, ThreadId, features};
use rune::{AppHandle, AppSpec, TextEdit, Tx, WindowHandle};

use graph::{Graph, ThreadInfo};

/// The navigator's button icon, in the style of Burrow's own (24 units,
/// 1.8 stroke): a compass.
pub static ICON: rune::Icon = rune::Icon {
    name: "burrow-navigator",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><path d="M15.5 8.5l-2 5-5 2 2-5z"/></g>"#,
};

/// The window's key (`--window navigator` in Rune's tooling).
pub const WINDOW: &str = "navigator";

/// What the window asks of the Burrow window.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Show this thread (the Burrow window then takes the keyboard).
    Open(ThreadId),
    /// Send this to the daemon.
    Send(ClientMsg),
}

/// How the window reads the app's state and has it act. Plain functions,
/// so they cross threads.
pub struct Hooks<S> {
    pub model: fn(&S) -> &Model,
    /// The thread the window shows, if any.
    pub focused: fn(&S) -> Option<&str>,
    /// The theme: dark, light, or `None` to follow the system.
    pub dark: fn(&S) -> Option<bool>,
    pub send: fn(&mut S, ClientMsg),
    pub act: fn(&mut S, Action, &mut Tx),
}

impl<S> Clone for Hooks<S> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S> Copy for Hooks<S> {}

/// What the window shows of the Burrow window's state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Feed {
    /// `None` until the daemon sent it (or when it has no navigator).
    pub state: Option<NavigatorState>,
    /// The daemon runs navigators.
    pub available: bool,
    pub connected: bool,
    /// The thread the Burrow window shows.
    pub focus: Option<ThreadId>,
    pub dark: Option<bool>,
    /// The threads the graph names, the focused one and those above it.
    pub threads: HashMap<ThreadId, ThreadInfo>,
    /// Unix ms when this was made.
    pub now: i64,
}

impl Feed {
    /// What `model` holds for the window, with `focus` the Burrow window's
    /// thread.
    pub fn build(model: &Model, focus: Option<&str>, dark: Option<bool>, now: i64) -> Feed {
        let state = model.navigator.clone();
        let mut threads = HashMap::new();
        let mut want: Vec<ThreadId> = state
            .iter()
            .flat_map(|s| s.nodes.iter().flat_map(|n| n.threads.iter().cloned()))
            .collect();
        // The focused thread and every thread above it, for its breadcrumb.
        let mut cur = focus.map(str::to_string);
        let mut seen = HashSet::new();
        while let Some(id) = cur {
            if !seen.insert(id.clone()) {
                break;
            }
            cur = model.thread(&id).and_then(|t| t.parent_id.clone());
            want.push(id);
        }
        for id in want {
            if let Some(t) = model.thread(&id) {
                threads.insert(
                    id,
                    ThreadInfo {
                        title: burrow_client::view::label(t, 8),
                        parent: t.parent_id.clone(),
                    },
                );
            }
        }
        Feed {
            state,
            available: model.has_feature(features::NAVIGATOR),
            connected: model.connected,
            focus: focus.map(str::to_string),
            dark,
            threads,
            now,
        }
    }
}

/// The window's own state.
pub struct Navigator {
    pub(crate) feed: Feed,
    /// Move to the node of the thread the Burrow window opens.
    pub follow: bool,
    /// Nodes folded or unfolded by hand (else [`Navigator::open_by_default`]).
    pub(crate) folds: HashMap<String, bool>,
    pub(crate) dormant_open: bool,
    pub(crate) log_open: bool,
    /// The reply strip shows (else one line).
    pub(crate) reply_open: bool,
    /// The whole conversation shows instead of the last reply.
    pub(crate) chat_open: bool,
    pub(crate) input: TextEdit,
    /// The node to scroll to at the next frame.
    pub(crate) reveal: Option<String>,
    /// Asks the Burrow window (on its thread) to do something.
    pub(crate) dispatch: Rc<dyn Fn(Action)>,
}

impl Default for Navigator {
    fn default() -> Self {
        Navigator {
            feed: Feed::default(),
            follow: true,
            folds: HashMap::new(),
            dormant_open: false,
            log_open: false,
            reply_open: true,
            chat_open: false,
            input: TextEdit::new(""),
            reveal: None,
            dispatch: Rc::new(|_| {}),
        }
    }
}

impl Navigator {
    /// A window that hands what it asks for to `f` instead of a Burrow
    /// window (tests, scenes).
    pub fn with_actions(f: impl Fn(Action) + 'static) -> Self {
        Navigator {
            dispatch: Rc::new(f),
            ..Navigator::default()
        }
    }

    /// Takes what the Burrow window shows now.
    pub fn set_feed(&mut self, feed: Feed) {
        let moved = feed.focus != self.feed.focus;
        let first = self.feed.state.is_none() && feed.state.is_some();
        self.feed = feed;
        if (moved || first) && self.follow {
            self.follow_focus();
        }
    }

    /// Unfolds the way to the focused thread's node and scrolls to it.
    pub(crate) fn follow_focus(&mut self) {
        let Some(state) = &self.feed.state else {
            return;
        };
        let Some(focus) = self.feed.focus.as_deref() else {
            return;
        };
        let g = Graph::new(&state.nodes);
        let Some(n) = g.node_of(focus, &self.feed.threads) else {
            return;
        };
        let path: Vec<String> = g.path(&n.id).iter().map(|n| n.id.clone()).collect();
        if let Some(root) = path.first()
            && g.dormant(root, graph::day_start(self.feed.now))
        {
            self.dormant_open = true;
        }
        // Everything above it opens; the node itself stays as it was.
        for id in &path[..path.len().saturating_sub(1)] {
            self.folds.insert(id.clone(), true);
        }
        self.reveal = Some(n.id.clone());
    }

    /// Whether a node shows its children when not folded by hand: unless
    /// it and all below it are finished with.
    pub(crate) fn open_by_default(g: &Graph, id: &str) -> bool {
        g.subtree(id).iter().any(|n| !graph::is_settled(n.state))
    }

    pub(crate) fn is_open(&self, g: &Graph, id: &str) -> bool {
        self.folds
            .get(id)
            .copied()
            .unwrap_or_else(|| Self::open_by_default(g, id))
    }

    /// Whether the visible outline has any root with children to collapse or expand.
    pub(crate) fn has_collapsible(&self, g: &Graph) -> bool {
        let day = graph::day_start(self.feed.now);
        g.roots.iter().any(|r| {
            (self.dormant_open || !g.dormant(&r.id, day)) && !g.children(&r.id).is_empty()
        })
    }

    /// Whether any currently visible collapsible root is open.
    pub(crate) fn any_open(&self, g: &Graph) -> bool {
        let day = graph::day_start(self.feed.now);
        g.roots.iter().any(|r| {
            (self.dormant_open || !g.dormant(&r.id, day))
                && !g.children(&r.id).is_empty()
                && self.is_open(g, &r.id)
        })
    }

    /// Collapses or expands every node that has children.
    pub(crate) fn set_all_open(&mut self, open: bool) {
        let Some(state) = &self.feed.state else {
            return;
        };
        let g = Graph::new(&state.nodes);
        let ids: Vec<String> = state
            .nodes
            .iter()
            .filter(|n| !g.children(&n.id).is_empty())
            .map(|n| n.id.clone())
            .collect();
        for id in ids {
            self.folds.insert(id, open);
        }
    }

    /// What the message box holds.
    pub fn input_text(&self) -> &str {
        &self.input.text
    }

    pub(crate) fn act(&self, a: Action) {
        (self.dispatch)(a);
    }

    pub(crate) fn ask(&self, r: NavRequest) {
        self.act(Action::Send(ClientMsg::Navigator { request: r }));
    }
}

// ------------------------------------------------------------- the app side

/// What was last sent: (navigator, threads, focus, theme, minute,
/// connection, features).
type SentKey = (u64, u64, Option<String>, Option<bool>, i64, u64, bool);

struct Link {
    nav: AppHandle<Navigator>,
    window: WindowHandle,
    main_window: Option<WindowHandle>,
    sent: Option<SentKey>,
    /// The navigator is watched on this connection.
    watching: Option<u64>,
    /// The window shows: opened by [`toggle`] and not closed since.
    open: bool,
}

thread_local! {
    static LINK: RefCell<Option<Link>> = const { RefCell::new(None) };
}

/// Adds the navigator's window (hidden until [`toggle`]) to `app`, whose
/// state `main` reaches and `hooks` reads.
pub fn attach<S: 'static>(
    mut app: rune::App<S>,
    main: AppHandle<S>,
    hooks: Hooks<S>,
) -> rune::App<S> {
    let dispatch: Rc<dyn Fn(Action)> = Rc::new(move |a: Action| {
        main.update(move |s: &mut S, tx: &mut Tx| {
            let focus = matches!(a, Action::Open(_));
            (hooks.act)(s, a, tx);
            if focus {
                LINK.with(|l| {
                    if let Some(w) = l.borrow().as_ref().and_then(|l| l.main_window.as_ref()) {
                        w.focus();
                    }
                });
            }
        })
    });
    let nav = Navigator {
        dispatch,
        ..Navigator::default()
    };
    let spec = rune::WindowSpec::new(WINDOW, spec())
        .state(nav)
        .options(rune::WindowOptions {
            visible: false,
            ..rune::WindowOptions::default()
        })
        .map_app(|app| app.on_close(closed));
    let (handle, window) = app.window(spec);
    LINK.with(|l| {
        *l.borrow_mut() = Some(Link {
            nav: handle,
            window,
            main_window: None,
            sent: None,
            watching: None,
            open: false,
        })
    });
    app.on_ready(|w: &WindowHandle| {
        LINK.with(|l| {
            if let Some(l) = l.borrow_mut().as_mut() {
                l.main_window = Some(w.clone());
            }
        })
    })
}

/// The window closed (it hides): nothing more is sent to it.
fn closed(_n: &mut Navigator, _tx: &mut Tx) {
    LINK.with(|l| {
        if let Some(l) = l.borrow_mut().as_mut() {
            l.open = false;
        }
    });
}

/// Shows the window, or brings it forward when it shows.
pub fn toggle() {
    LINK.with(|l| {
        if let Some(l) = l.borrow_mut().as_mut() {
            l.sent = None;
            l.open = true;
            l.window.show();
            l.window.focus();
        }
    })
}

/// Whether the app has a navigator window to open.
pub fn available() -> bool {
    LINK.with(|l| l.borrow().is_some())
}

/// Sends the window what changed in `s` since the last time, while it
/// shows, and watches the navigator while it does. Call it from the app's
/// `poll`.
pub fn sync<S>(s: &mut S, hooks: &Hooks<S>) {
    let msg = LINK.with(|l| {
        let mut l = l.borrow_mut();
        let l = l.as_mut()?;
        let shows = l.open;
        let model = (hooks.model)(s);
        let conn = model.snapshots;
        let want = shows && model.connected && model.has_feature(features::NAVIGATOR);
        let msg = match (want, l.watching == Some(conn)) {
            (true, false) => {
                l.watching = Some(conn);
                Some(ClientMsg::WatchNavigator { on: true })
            }
            (false, true) => {
                l.watching = None;
                Some(ClientMsg::WatchNavigator { on: false })
            }
            _ => None,
        };
        if !shows {
            return msg;
        }
        let now = now_ms();
        let focus = (hooks.focused)(s).map(str::to_string);
        let dark = (hooks.dark)(s);
        let key = (
            model.navigator_rev,
            model.threads_rev(),
            focus.clone(),
            dark,
            now / 60_000,
            conn,
            model.connected,
        );
        if l.sent.as_ref() != Some(&key) {
            l.sent = Some(key);
            let feed = Feed::build(model, focus.as_deref(), dark, now);
            l.nav.update(move |n, _| n.set_feed(feed));
        }
        msg
    });
    if let Some(m) = msg {
        (hooks.send)(s, m);
    }
}

pub(crate) fn now_ms() -> i64 {
    rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The window.
pub fn spec() -> AppSpec<Navigator> {
    AppSpec {
        poll: Some(view::poll),
        min_size: Some((360.0, 420.0)),
        families: ("Noto Sans, Inter", "ui-monospace"),
        ..AppSpec::new(
            "Burrow navigator",
            (560.0, 900.0),
            Navigator::default,
            view::view,
        )
    }
}

pub use view::{INPUT_KEY, NODE_KEY};
