//! Burrow's map (docs/CANVAS.md): a second window beside a Burrow window,
//! with every topic, session and branch on a plane you zoom and pan. It is
//! read-only: a click opens the thread in the Burrow window (and gives that
//! window the keyboard), a waiting card answers its permission, a
//! right-click files a session under a topic, and Ctrl+F searches as the
//! left bar does.
//!
//! The app embeds it in four places, all behind its `canvas` feature:
//! [`attach`] when it builds the app, [`sync`] from its `poll`, [`toggle`]
//! from a button, and the [`Hooks`] it hands over, which carry out what the
//! map asks for ([`Action`]). The map reads the app's [`Model`] only on the
//! app's side, into a [`feed::Feed`] it sends over when something changed.

pub mod feed;
pub mod layout;
mod view;
mod zones;

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use burrow_client::Model;
use burrow_protocol::{ClientMsg, ThreadId, features};
use rune::{AppHandle, AppSpec, TextEdit, Tx, WindowHandle};
use rune_kit::ZoomPan;

use feed::Feed;
use layout::{Layout, Places};

/// The map's button icon, in the style of Burrow's own (24 units, 1.8 stroke).
pub static ICON: rune::Icon = rune::Icon {
    name: "burrow-map",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="7" cy="7.5" r="2.3"/><circle cx="17" cy="9" r="2.3"/><circle cx="10.5" cy="17" r="2.3"/><path d="M9.1 8.3l5.6.5M15.6 10.9l-3.7 4.4M8.2 9.6l1.5 5.2"/></g>"#,
};

/// The window's key (`--window canvas` in Rune's tooling).
pub const WINDOW: &str = "canvas";

/// What the map asks of the Burrow window.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Show this thread (the Burrow window then takes the keyboard).
    Open(ThreadId),
    /// Send this to the daemon (answering a permission, filing a session).
    Send(ClientMsg),
    /// Ask for a topic's name and file this session's tree under it.
    NewTopic(ThreadId),
}

/// How the map reads the app's state and has it act. Plain functions, so
/// they cross threads.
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

/// The map's own state, in its window.
pub struct Canvas {
    pub(crate) feed: Feed,
    pub(crate) layout: Layout,
    pub(crate) places: Places,
    pub(crate) zoom: ZoomPan,
    /// Move the view to the thread the Burrow window opens.
    pub follow: bool,
    pub(crate) search: Option<TextEdit>,
    /// The query the matches are for, and the matches, best first.
    pub(crate) matches: Option<(String, Vec<ThreadId>)>,
    /// A thread's right-click menu: which, and where (window points).
    pub(crate) menu: Option<(ThreadId, (f32, f32))>,
    /// The camera in `places` is to be applied at the next frame.
    pub(crate) restore: bool,
    /// The view changed since it was last saved, at this time.
    pub(crate) camera_dirty: Option<f64>,
    /// Asks the Burrow window (on its thread) to do something.
    pub(crate) dispatch: Rc<dyn Fn(Request)>,
    /// The thread to move the view to once it is laid out.
    pub(crate) reveal: Option<ThreadId>,
    /// The pane's size at the last build.
    pub(crate) pane: std::cell::Cell<[f32; 2]>,
    /// The query last sent to be searched.
    pub(crate) asked: String,
    /// Search answers given on this thread ([`Canvas::with_actions`]).
    pub(crate) answers: Rc<RefCell<Option<Vec<ThreadId>>>>,
}

/// From the map to the app's side.
pub(crate) enum Request {
    Act(Action),
    Search(String),
}

impl Default for Canvas {
    fn default() -> Self {
        Canvas {
            feed: Feed::default(),
            layout: Layout::default(),
            places: Places::default(),
            zoom: ZoomPan::new(),
            follow: true,
            search: None,
            matches: None,
            menu: None,
            restore: false,
            camera_dirty: None,
            dispatch: Rc::new(|_| {}),
            reveal: None,
            pane: std::cell::Cell::new([0.0, 0.0]),
            asked: String::new(),
            answers: Rc::default(),
        }
    }
}

impl Canvas {
    /// A map that sends what it asks for to `dispatch` (tests, scenes).
    pub fn new(places: Places) -> Self {
        Canvas {
            restore: places.camera.is_some(),
            places,
            ..Canvas::default()
        }
    }

    /// Hands what the map asks for to `f` instead of a Burrow window, with
    /// searches answered from `model` (tests, scenes).
    pub fn with_actions(mut self, model: Model, f: impl Fn(Action) + 'static) -> Self {
        let f = Rc::new(f);
        let model = Rc::new(model);
        let me: Rc<RefCell<Option<Vec<ThreadId>>>> = Rc::default();
        self.answers = me.clone();
        self.dispatch = Rc::new(move |r| match r {
            Request::Act(a) => f(a),
            Request::Search(q) => *me.borrow_mut() = Some(search(&model, &q, now_ms())),
        });
        self
    }

    /// Lays the current feed out again (after a change of layout).
    pub(crate) fn relayout(&mut self) {
        self.layout = layout::layout(&self.feed, &self.places);
    }

    /// Takes what the Burrow window shows now.
    pub fn set_feed(&mut self, feed: Feed) {
        let moved = feed.focus != self.feed.focus;
        if self.places.assign(&feed) {
            self.places.save();
        }
        self.layout = layout::layout(&feed, &self.places);
        self.feed = feed;
        if moved && self.follow {
            self.reveal = self.feed.focus.clone();
        }
        let on_map = layout::ids(&self.layout);
        if self
            .menu
            .as_ref()
            .is_some_and(|(id, _)| !on_map.contains(id.as_str()))
        {
            self.menu = None;
        }
    }

    pub(crate) fn act(&self, a: Action) {
        (self.dispatch)(Request::Act(a));
    }

    /// The matches of the search, when one is open with words in it.
    pub(crate) fn matched(&self) -> Option<HashSet<&str>> {
        let q = self.search.as_ref()?.text.trim();
        if q.is_empty() {
            return None;
        }
        let (for_q, ids) = self.matches.as_ref()?;
        (for_q.trim() == q).then(|| ids.iter().map(String::as_str).collect())
    }
}

// ------------------------------------------------------------- the app side

/// The map, as the app's side holds it (one per process: one Burrow window).
/// See [`Link::sent`].
type SentKey = (u64, u64, u64, Option<String>, Option<bool>, i64, u64);

struct Link {
    canvas: AppHandle<Canvas>,
    window: WindowHandle,
    main_window: Option<WindowHandle>,
    /// What was last sent: (threads, topics' statuses, gists, focus, theme,
    /// minute, connection).
    sent: Option<SentKey>,
    /// Gists are asked for on this connection.
    watching: Option<u64>,
    /// The map shows: opened by [`toggle`] and not closed since.
    open: bool,
}

thread_local! {
    static LINK: RefCell<Option<Link>> = const { RefCell::new(None) };
}

/// Adds the map's window (hidden until [`toggle`]) to `app`, whose state
/// `main` reaches and `hooks` reads.
pub fn attach<S: 'static>(
    mut app: rune::App<S>,
    main: AppHandle<S>,
    hooks: Hooks<S>,
) -> rune::App<S> {
    let dispatch: Rc<dyn Fn(Request)> = Rc::new(move |r: Request| {
        main.update(move |s: &mut S, tx: &mut Tx| match r {
            Request::Act(a) => {
                let focus = matches!(a, Action::Open(_) | Action::NewTopic(_));
                (hooks.act)(s, a, tx);
                if focus {
                    LINK.with(|l| {
                        if let Some(w) = l.borrow().as_ref().and_then(|l| l.main_window.as_ref()) {
                            w.focus();
                        }
                    });
                }
            }
            Request::Search(q) => {
                let ids = search((hooks.model)(s), &q, now_ms());
                LINK.with(|l| {
                    if let Some(l) = l.borrow().as_ref() {
                        l.canvas.update(move |c, _| c.matches = Some((q, ids)));
                    }
                });
            }
        })
    });
    let mut canvas = Canvas::new(Places::load());
    canvas.dispatch = dispatch;
    let spec = rune::WindowSpec::new(WINDOW, spec())
        .state(canvas)
        .options(rune::WindowOptions {
            visible: false,
            ..rune::WindowOptions::default()
        })
        .map_app(|app| app.on_close(closed));
    let (handle, window) = app.window(spec);
    LINK.with(|l| {
        *l.borrow_mut() = Some(Link {
            canvas: handle,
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

/// The map's window closed (it hides): nothing more is sent to it.
fn closed(c: &mut Canvas, _tx: &mut Tx) {
    c.save_view();
    LINK.with(|l| {
        if let Some(l) = l.borrow_mut().as_mut() {
            l.open = false;
        }
    });
}

/// Shows the map, or brings it forward when it shows.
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

/// Whether the app has a map to open.
pub fn available() -> bool {
    LINK.with(|l| l.borrow().is_some())
}

/// Sends the map what changed in `s` since the last time, while it shows.
/// Call it from the app's `poll`.
pub fn sync<S>(s: &mut S, hooks: &Hooks<S>) {
    let msg = LINK.with(|l| {
        let mut l = l.borrow_mut();
        let l = l.as_mut()?;
        let shows = l.open;
        let model = (hooks.model)(s);
        let conn = model.snapshots;
        // Gists are written while a map shows them.
        let want = shows && model.connected && model.has_feature(features::GISTS);
        let msg = match (want, l.watching == Some(conn)) {
            (true, false) => {
                l.watching = Some(conn);
                Some(ClientMsg::WatchGists { on: true })
            }
            (false, true) => {
                l.watching = None;
                Some(ClientMsg::WatchGists { on: false })
            }
            _ => None,
        };
        if !shows {
            return msg;
        }
        let now = now_ms();
        let status_rev = model
            .statuses
            .iter()
            .map(|s| s.written_at as u64)
            .fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(b));
        let focus = (hooks.focused)(s).map(str::to_string);
        let dark = (hooks.dark)(s);
        let key = (
            model.threads_rev(),
            status_rev,
            model.gists_rev,
            focus.clone(),
            dark,
            now / 60_000,
            conn,
        );
        if l.sent.as_ref() != Some(&key) {
            l.sent = Some(key);
            let feed = feed::build(model, focus.as_deref(), dark, now);
            l.canvas.update(move |c, _| c.set_feed(feed));
        }
        msg
    });
    if let Some(m) = msg {
        (hooks.send)(s, m);
    }
}

/// The threads matching `query` as the left bar's search finds them: the
/// matching trees' roots, the most recently active first.
pub fn search(model: &Model, query: &str, now: i64) -> Vec<ThreadId> {
    let mut trees: Vec<_> = burrow_client::view::search_groups(model, query, now)
        .into_iter()
        .flat_map(|g| g.trees.into_iter())
        .collect();
    trees.sort_by_key(|t| std::cmp::Reverse(t.latest));
    trees.into_iter().map(|t| t.thread.id.clone()).collect()
}

pub(crate) fn now_ms() -> i64 {
    rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The map's window.
pub fn spec() -> AppSpec<Canvas> {
    AppSpec {
        poll: Some(view::poll),
        on_key: Some(view::on_key),
        min_size: Some((420.0, 320.0)),
        families: ("Noto Sans, Inter", "ui-monospace"),
        ..AppSpec::new("Burrow map", (1100.0, 800.0), Canvas::default, view::view)
    }
}

pub use view::{CARD_KEY, SEARCH_KEY};
