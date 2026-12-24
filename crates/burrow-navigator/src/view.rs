//! Drawing the navigator window, and what its controls do.
//!
//! Top to bottom: a toolbar, the breadcrumb of the thread the Burrow window
//! shows, the outline (today's goals, then the dormant ones folded), the
//! navigator's changes with Undo, its last reply, and the box to talk to it.

use std::collections::HashSet;

use burrow_protocol::navigator::{NavNode, NavRequest, NodeKind, NodeState};
use rune::{
    Color, Cursor, Cx, El, Icon, ScrollSpec, TextEdit, TextStyle, Tx, col, el, icon, row, text,
    text_input,
};
use rune_kit::markdown::{Markdown, MarkdownStyle};
use rune_kit::{Kit, PaletteSeed};

use crate::graph::{self, Graph};
use crate::{Action, Navigator};

/// The message box's key.
pub const INPUT_KEY: &str = "nav-input";
const OUTLINE: &str = "nav-outline";

/// A node's row key, for tests and scrolling to it.
#[allow(non_snake_case)]
pub fn NODE_KEY(id: &str) -> String {
    format!("node-{id}")
}

const UI: TextStyle = TextStyle::new(13.0, 450.0);
const UI_STRONG: TextStyle = TextStyle::new(13.0, 600.0);
const SMALL: TextStyle = TextStyle::new(12.0, 430.0);
const GOAL: TextStyle = TextStyle::new(15.0, 620.0);
const STEP: TextStyle = TextStyle::new(13.5, 470.0);
const NOTE: TextStyle = TextStyle::new(13.0, 430.0).italic();
const TAG: TextStyle = TextStyle::new(10.5, 650.0);
const INPUT: TextStyle = TextStyle::new(14.0, 430.0).lh(21.0);

/// The window's colours, the same as Burrow's own theme.
#[derive(Clone, Copy)]
struct Pal {
    bg: Color,
    bar: Color,
    card: Color,
    border: Color,
    hover: Color,
    text: Color,
    text2: Color,
    text3: Color,
    accent: Color,
    on_accent: Color,
    danger: Color,
    wait: Color,
    done: Color,
}

fn rgb(c: u32) -> Color {
    rune::color::hex(&format!("#{c:06x}")).unwrap_or(Color {
        r: 0.5,
        g: 0.5,
        b: 0.5,
        a: 1.0,
    })
}

impl Pal {
    fn new(dark: bool) -> Pal {
        if dark {
            Pal {
                bg: rgb(0x1f1e1c),
                bar: rgb(0x1d1c1a),
                card: rgb(0x302f2c),
                border: rgb(0x45433e),
                hover: rgb(0x3a3935),
                text: rgb(0xebe8e1),
                text2: rgb(0xaba79e),
                text3: rgb(0x7e7a72),
                accent: rgb(0xe3894c),
                on_accent: rgb(0x1d1c1a),
                danger: rgb(0xe5675c),
                wait: rgb(0xd9b44a),
                done: rgb(0x7fae72),
            }
        } else {
            Pal {
                bg: rgb(0xf4f2ee),
                bar: rgb(0xf0eee9),
                card: rgb(0xffffff),
                border: rgb(0xdcd7cd),
                hover: rgb(0xe8e4dc),
                text: rgb(0x2a2825),
                text2: rgb(0x5f5b53),
                text3: rgb(0x8d897f),
                accent: rgb(0xc4621f),
                on_accent: rgb(0xffffff),
                danger: rgb(0xc8473d),
                wait: rgb(0xa77d12),
                done: rgb(0x4f8a43),
            }
        }
    }

    fn markdown(&self) -> MarkdownStyle {
        MarkdownStyle::from_kit(&Kit::from_palette(PaletteSeed {
            bg: self.card,
            fg: self.text,
            accent: self.accent,
        }))
        .text(self.text)
        .muted(self.text2)
        .link(self.accent)
        .strong_color(self.text)
        .heading_color(self.text)
        .body_font(TextStyle::new(13.5, 420.0).lh(20.5))
    }

    /// A state's icon and colour.
    fn state(&self, s: NodeState) -> (&'static Icon, Color) {
        match s {
            NodeState::Open => (&OPEN, self.text3),
            NodeState::Active => (&ACTIVE, self.accent),
            NodeState::Blocked => (&BLOCKED, self.danger),
            NodeState::Waiting => (&WAITING, self.wait),
            NodeState::Done => (&DONE, self.done),
            NodeState::Parked => (&PARKED, self.text3),
            NodeState::Dropped => (&DROPPED, self.text3),
        }
    }
}

macro_rules! glyph {
    ($name:ident, $id:literal, $body:literal) => {
        static $name: Icon = Icon {
            name: $id,
            view: 24.0,
            body: concat!(
                r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">"#,
                $body,
                "</g>"
            ),
        };
    };
}

glyph!(OPEN, "nav-open", r#"<circle cx="12" cy="12" r="7"/>"#);
glyph!(
    ACTIVE,
    "nav-active",
    r#"<path d="M8.5 6.5l9 5.5-9 5.5z" fill="currentColor"/>"#
);
glyph!(
    BLOCKED,
    "nav-blocked",
    r#"<circle cx="12" cy="12" r="7.5"/><path d="M6.8 6.8l10.4 10.4"/>"#
);
glyph!(
    WAITING,
    "nav-waiting",
    r#"<circle cx="12" cy="12" r="7.5"/><path d="M9.8 9.6a2.3 2.3 0 1 1 3.2 2.1c-.7.3-1 .8-1 1.5"/><path d="M12 16.4h.01"/>"#
);
glyph!(DONE, "nav-done", r#"<path d="M5.5 12.5l4.2 4.2 8.8-9.4"/>"#);
glyph!(PARKED, "nav-parked", r#"<path d="M9.5 7v10M14.5 7v10"/>"#);
glyph!(
    DROPPED,
    "nav-dropped",
    r#"<path d="M7 7l10 10M17 7L7 17"/>"#
);
glyph!(CHEVRON_RIGHT, "nav-chev-r", r#"<path d="M10 7l5 5-5 5"/>"#);
glyph!(CHEVRON_DOWN, "nav-chev-d", r#"<path d="M7 10l5 5 5-5"/>"#);
glyph!(
    HERE,
    "nav-here",
    r#"<circle cx="12" cy="12" r="3.2" fill="currentColor"/><circle cx="12" cy="12" r="7.5"/>"#
);

/// "now", "12m", "5h", "3d".
fn age(ms: i64) -> String {
    match ms.max(0) / 60_000 {
        0 => "now".into(),
        m if m < 60 => format!("{m}m"),
        m if m < 48 * 60 => format!("{}h", m / 60),
        m => format!("{}d", m / (24 * 60)),
    }
}

fn button(p: &Pal, key: &str, label: &str, on: bool) -> El {
    let e = text(label.to_string())
        .key(key.to_string())
        .font(UI)
        .padding(5.0)
        .px(10.0)
        .radius(8.0)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string());
    if on {
        e.fill(p.accent.alpha(0.16))
            .border(1.0, p.accent)
            .color(p.text)
    } else {
        e.color(p.text2).border(1.0, p.border).hover_fill(p.hover)
    }
}

fn primary(p: &Pal, key: &str, label: &str) -> El {
    text(label.to_string())
        .key(key.to_string())
        .font(UI_STRONG)
        .padding(6.0)
        .px(12.0)
        .radius(8.0)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string())
        .fill(p.accent)
        .color(p.on_accent)
}

/// A small text link-like button.
fn link(p: &Pal, key: String, label: &str) -> El {
    text(label.to_string())
        .key(key)
        .font(SMALL)
        .color(p.accent)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string())
        .px(4.0)
        .radius(4.0)
        .hover_fill(p.hover)
}

pub fn view(n: &Navigator, cx: &mut Cx<Navigator>) -> El {
    let p = Pal::new(n.feed.dark.unwrap_or_else(|| cx.system_dark()));
    let body = match notice(n) {
        Some(msg) => el()
            .key("nav-body")
            .w_full()
            .grow(1.0)
            .center()
            .padding(24.0)
            .child(text(msg).font(UI).color(p.text3).wrap()),
        None if n.scope.is_some() || n.feed.state.as_ref().is_some_and(|s| s.scope.is_empty()) => {
            scope_picker(n, &p)
        }
        None => outline(n, &p),
    };
    col()
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(toolbar(n, &p))
        .child(breadcrumb(n, &p))
        .child(body)
        .children(n.feed.state.is_some().then(|| bottom(n, &p)))
}

/// Why there is nothing to show yet, if so.
fn notice(n: &Navigator) -> Option<String> {
    if !n.feed.connected {
        return Some("Waiting for Burrow\u{2026}".into());
    }
    if !n.feed.available {
        return Some("This burrowd has no navigator. Update Burrow and restart it.".into());
    }
    if n.feed.state.is_none() {
        return Some("Loading the navigator\u{2026}".into());
    }
    None
}

fn toolbar(n: &Navigator, p: &Pal) -> El {
    let state = n.feed.state.as_ref();
    let mut bar = row()
        .w_full()
        .gap(8.0)
        .padding(8.0)
        .px(12.0)
        .center_y()
        .fill(p.bar)
        .child(icon(&crate::ICON, 17.0).color(p.accent))
        .child(text("Navigator").font(UI_STRONG).color(p.text))
        .children(
            state
                .filter(|s| !s.agent.is_empty())
                .map(|s| text(s.agent.clone()).font(SMALL).color(p.text3)),
        )
        .child(el().grow(1.0));
    if state.is_some() {
        bar = bar.child(
            button(p, "nav-scope", "Sessions", n.scope.is_some())
                .help("Choose the sessions the navigator looks at")
                .on_press(|n: &mut Navigator| {
                    n.scope = match n.scope {
                        Some(_) => None,
                        None => Some(
                            n.feed
                                .state
                                .as_ref()
                                .map(|s| s.scope.iter().cloned().collect())
                                .unwrap_or_default(),
                        ),
                    };
                }),
        );
    }
    bar.child(
        button(p, "nav-follow", "Follow", n.follow)
            .help("Show where the thread your Burrow window opens fits")
            .on_press(|n: &mut Navigator| {
                n.follow = !n.follow;
                if n.follow {
                    n.follow_focus();
                }
            }),
    )
}

/// The path from its goal down to the focused thread's node.
fn breadcrumb(n: &Navigator, p: &Pal) -> El {
    let bar = row()
        .key("nav-crumbs")
        .w_full()
        .gap(4.0)
        .padding(8.0)
        .px(12.0)
        .center_y()
        .flex_wrap()
        .fill(p.card)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border);
    let Some(state) = n.feed.state.as_ref() else {
        return bar.child(text(" ").font(UI));
    };
    let Some(focus) = n.feed.focus.as_deref() else {
        return bar.child(
            text("Open a thread in Burrow to see where it fits.")
                .font(UI)
                .color(p.text3),
        );
    };
    let g = Graph::new(&state.nodes);
    let Some(node) = g.node_of(focus, &n.feed.threads) else {
        let mut bar = bar
            .child(icon(&HERE, 14.0).color(p.text3))
            .child(text("Not placed yet").font(UI).color(p.text2))
            .child(el().grow(1.0));
        if !state.busy {
            let id = focus.to_string();
            bar = bar.child(
                button(p, "nav-place", "Place", false)
                    .help("Ask the navigator where this thread fits")
                    .on_press(move |n: &mut Navigator| {
                        n.ask(NavRequest::Place { thread: id.clone() })
                    }),
            );
        }
        return bar;
    };
    let path = g.path(&node.id);
    let last = path.len().saturating_sub(1);
    let mut bar = bar.child(icon(&HERE, 14.0).color(p.accent));
    for (i, s) in path.iter().enumerate() {
        if i > 0 {
            bar = bar.child(text("\u{203a}").font(UI).color(p.text3));
        }
        let (glyph, hue) = p.state(s.state);
        let mut seg = row()
            .key(format!("crumb-{}", s.id))
            .gap(4.0)
            .center_y()
            .px(5.0)
            .py(2.0)
            .radius(6.0)
            .hover_fill(p.hover)
            .cursor(Cursor::Pointer)
            .role("button")
            .label(s.title.clone())
            .child(icon(glyph, 12.0).color(hue))
            .child(
                text(s.title.clone())
                    .font(if i == last { UI_STRONG } else { UI })
                    .color(if i == last { p.text } else { p.text2 }),
            );
        if i == last {
            seg = seg.fill(p.accent.alpha(0.12));
        }
        let id = s.id.clone();
        let first = s.threads.first().cloned();
        bar = bar.child(seg.on_press(move |n: &mut Navigator| {
            n.reveal = Some(id.clone());
            if let Some(t) = &first {
                n.act(Action::Open(t.clone()));
            }
        }));
    }
    bar
}

fn outline(n: &Navigator, p: &Pal) -> El {
    let state = n.feed.state.as_ref().expect("checked");
    let g = Graph::new(&state.nodes);
    let day = graph::day_start(n.feed.now);
    let here = n
        .feed
        .focus
        .as_deref()
        .and_then(|f| g.node_of(f, &n.feed.threads))
        .map(|n| n.id.clone());
    let (dormant, today): (Vec<&NavNode>, Vec<&NavNode>) =
        g.roots.iter().partition(|r| g.dormant(&r.id, day));
    let mut list = col().w_full().gap(2.0).padding(10.0).px(12.0);
    if state.nodes.is_empty() {
        list = list.child(
            text(if state.updated_at.is_none() {
                "Nothing here yet. Press Update and the navigator reads the sessions you chose and lays out what you are trying to get done."
            } else {
                "The navigator found nothing to track in these sessions."
            })
            .font(UI)
            .color(p.text3)
            .wrap()
            .padding(12.0),
        );
    } else if today.is_empty() {
        list = list.child(
            text("Nothing live today.")
                .font(UI)
                .color(p.text3)
                .padding(8.0),
        );
    }
    for r in &today {
        list = list.child(subtree(n, p, &g, r, 0, here.as_deref()));
    }
    if !dormant.is_empty() {
        let open = n.dormant_open;
        list = list.child(
            row()
                .key("nav-dormant")
                .w_full()
                .gap(6.0)
                .mt(14.0)
                .py(4.0)
                .center_y()
                .cursor(Cursor::Pointer)
                .role("button")
                .label("Dormant goals")
                .child(icon(if open { &CHEVRON_DOWN } else { &CHEVRON_RIGHT }, 14.0).color(p.text3))
                .child(
                    text(format!("Dormant ({})", dormant.len()))
                        .font(UI_STRONG)
                        .color(p.text3),
                )
                .child(el().grow(1.0).h(1.0).fill(p.border))
                .on_press(|n: &mut Navigator| n.dormant_open = !n.dormant_open),
        );
        if open {
            for r in &dormant {
                list = list.child(subtree(n, p, &g, r, 0, here.as_deref()));
            }
        }
    }
    list = list.children(log(n, p));
    col()
        .key(OUTLINE)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(list)
}

/// A node, and below it its children while it is open.
fn subtree(
    n: &Navigator,
    p: &Pal,
    g: &Graph,
    node: &NavNode,
    depth: usize,
    here: Option<&str>,
) -> El {
    let kids = g.children(&node.id);
    let open = n.is_open(g, &node.id);
    let mut out =
        col()
            .w_full()
            .gap(2.0)
            .child(node_row(n, p, node, depth, open, !kids.is_empty(), here));
    if open {
        for k in kids {
            out = out.child(subtree(n, p, g, k, depth + 1, here));
        }
    }
    out
}

fn node_row(
    n: &Navigator,
    p: &Pal,
    node: &NavNode,
    depth: usize,
    open: bool,
    has_kids: bool,
    here: Option<&str>,
) -> El {
    let is_here = here == Some(node.id.as_str());
    let settled = graph::is_settled(node.state);
    let (glyph, hue) = p.state(node.state);
    let indent = 18.0 * depth as f32;
    let goal = node.kind == NodeKind::Goal || depth == 0;
    let title_color = if settled { p.text3 } else { p.text };
    let mut title = text(node.title.clone())
        .font(match node.kind {
            NodeKind::Note => NOTE,
            _ if goal => GOAL,
            _ => STEP,
        })
        .color(if node.kind == NodeKind::Note {
            p.text2
        } else {
            title_color
        })
        .wrap()
        .grow(1.0)
        .min_w(0.0);
    if node.state == NodeState::Dropped {
        title = title.strike(0, node.title.len(), None);
    }
    let fold = {
        let id = node.id.clone();
        let chevron = if has_kids {
            icon(if open { &CHEVRON_DOWN } else { &CHEVRON_RIGHT }, 14.0)
                .color(p.text3)
                .key(format!("fold-{}", node.id))
                .cursor(Cursor::Pointer)
                .role("button")
                .label(if open { "Fold" } else { "Unfold" })
                .on_press(move |n: &mut Navigator| {
                    let g_open = {
                        let state = n.feed.state.as_ref();
                        state.map(|s| {
                            let g = Graph::new(&s.nodes);
                            n.is_open(&g, &id)
                        })
                    };
                    if let Some(o) = g_open {
                        n.folds.insert(id.clone(), !o);
                    }
                })
        } else {
            el().size(14.0, 14.0)
        };
        el().w(16.0).pt(if goal { 3.0 } else { 2.0 }).child(chevron)
    };
    let tag = match node.kind {
        NodeKind::Blocker => Some(("BLOCKER", p.danger)),
        NodeKind::Question => Some(("FOR YOU", p.wait)),
        _ => None,
    }
    .map(|(t, c)| {
        text(t)
            .font(TAG)
            .color(c)
            .px(5.0)
            .py(1.0)
            .radius(4.0)
            .border(1.0, c.alpha(0.5))
            .mt(2.0)
    });
    let head = row()
        .w_full()
        .gap(6.0)
        .items_start()
        .child(fold)
        .child(
            el().pt(if goal { 3.0 } else { 2.0 })
                .child(icon(glyph, if goal { 16.0 } else { 14.0 }).color(hue)),
        )
        .children(tag)
        .child(title)
        .children(is_here.then(|| text("you are here").font(TAG).color(p.accent).mt(3.0)))
        .children((node.updated_at > 0).then(|| {
            text(age(n.feed.now - node.updated_at))
                .font(SMALL)
                .color(p.text3)
                .mt(2.0)
        }));
    let mut body = col().w_full().gap(3.0).child(head);
    let pad = 16.0 + 6.0 + if goal { 16.0 } else { 14.0 } + 6.0;
    if let Some(note) = node.note.as_deref().filter(|s| !s.trim().is_empty()) {
        body = body.child(
            text(note.to_string())
                .font(SMALL)
                .color(p.text2)
                .wrap()
                .pl(pad),
        );
    }
    if let Some(s) = node.suggest.as_deref().filter(|s| !s.trim().is_empty()) {
        body = body.child(
            row()
                .ml(pad)
                .gap(6.0)
                .padding(5.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.accent.alpha(0.13))
                .border(1.0, p.accent.alpha(0.45))
                .child(text("\u{2192}").font(UI_STRONG).color(p.accent))
                .child(
                    text(s.to_string())
                        .font(UI)
                        .color(p.text)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    if open && node.threads.len() > 1 {
        let mut threads = row().pl(pad).gap(4.0).flex_wrap();
        for (i, t) in node.threads.iter().enumerate() {
            let name = n
                .feed
                .threads
                .get(t)
                .map(|i| i.title.clone())
                .unwrap_or_else(|| "a thread".into());
            let id = t.clone();
            threads = threads.child(
                link(p, format!("thread-{}-{i}", node.id), &name)
                    .on_press(move |n: &mut Navigator| n.act(Action::Open(id.clone()))),
            );
        }
        body = body.child(threads);
    }
    let first = node.threads.first().cloned();
    let mut card = row()
        .key(NODE_KEY(&node.id))
        .w_full()
        .padding(5.0)
        .px(6.0)
        .radius(8.0)
        .child(body);
    if is_here {
        card = card
            .fill(p.accent.alpha(0.10))
            .border(1.0, p.accent.alpha(0.55));
    } else if first.is_some() {
        card = card.hover_fill(p.hover);
    }
    if goal && depth == 0 {
        card = card.mt(6.0);
    }
    if let Some(t) = first {
        card = card
            .cursor(Cursor::Pointer)
            .role("button")
            .label(node.title.clone())
            .on_press(move |n: &mut Navigator| n.act(Action::Open(t.clone())));
    }
    row().w_full().pl(indent).child(card)
}

/// The navigator's changes outside its graph, latest first, with Undo.
fn log(n: &Navigator, p: &Pal) -> Option<El> {
    let state = n.feed.state.as_ref()?;
    if state.log.is_empty() {
        return None;
    }
    let open = n.log_open;
    let mut out = col().w_full().gap(4.0).mt(16.0).child(
        row()
            .key("nav-log")
            .w_full()
            .gap(6.0)
            .py(4.0)
            .center_y()
            .cursor(Cursor::Pointer)
            .role("button")
            .label("What the navigator changed")
            .child(icon(if open { &CHEVRON_DOWN } else { &CHEVRON_RIGHT }, 14.0).color(p.text3))
            .child(
                text(format!("Changes ({})", state.log.len()))
                    .font(UI_STRONG)
                    .color(p.text3),
            )
            .child(el().grow(1.0).h(1.0).fill(p.border))
            .on_press(|n: &mut Navigator| n.log_open = !n.log_open),
    );
    if !open {
        return Some(out);
    }
    for e in state.log.iter().take(12) {
        let id = e.id;
        out = out.child(
            row()
                .w_full()
                .gap(8.0)
                .pl(20.0)
                .center_y()
                .child(
                    text(e.text.clone())
                        .font(SMALL)
                        .color(if e.undone { p.text3 } else { p.text2 })
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(text(age(n.feed.now - e.at)).font(SMALL).color(p.text3))
                .child(if e.undone {
                    text("undone").font(SMALL).color(p.text3)
                } else {
                    link(p, format!("undo-{id}"), "Undo")
                        .on_press(move |n: &mut Navigator| n.ask(NavRequest::Undo { entry: id }))
                }),
        );
    }
    Some(out)
}

/// The sessions the navigator may look at: ticked ones, then Save.
fn scope_picker(n: &Navigator, p: &Pal) -> El {
    let state = n.feed.state.as_ref().expect("checked");
    let picked: HashSet<String> = n
        .scope
        .clone()
        .unwrap_or_else(|| state.scope.iter().cloned().collect());
    let mut list = col().w_full().gap(2.0).padding(12.0).child(
        text("Which sessions should the navigator look at? Tick a few you know well to try it.")
            .font(UI)
            .color(p.text2)
            .wrap()
            .pb(8.0),
    );
    if state.candidates.is_empty() {
        list = list.child(
            text("No sessions in the last 14 days.")
                .font(UI)
                .color(p.text3),
        );
    }
    for c in &state.candidates {
        let on = picked.contains(&c.thread);
        let id = c.thread.clone();
        list = list.child(
            row()
                .key(format!("scope-{}", c.thread))
                .w_full()
                .gap(8.0)
                .padding(5.0)
                .px(6.0)
                .radius(6.0)
                .center_y()
                .hover_fill(p.hover)
                .cursor(Cursor::Pointer)
                .role("checkbox")
                .label(c.title.clone())
                .child(
                    el().size(16.0, 16.0)
                        .radius(4.0)
                        .border(1.5, if on { p.accent } else { p.text3 })
                        .fill(if on { p.accent } else { p.card })
                        .center()
                        .children(on.then(|| icon(&DONE, 13.0).color(p.on_accent))),
                )
                .child(
                    text(c.title.clone())
                        .font(UI)
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .children(c.topic.clone().map(|t| text(t).font(SMALL).color(p.text3)))
                .child(
                    text(age(n.feed.now - c.updated_at))
                        .font(SMALL)
                        .color(p.text3),
                )
                .on_press(move |n: &mut Navigator| {
                    let base: HashSet<String> = n
                        .feed
                        .state
                        .as_ref()
                        .map(|s| s.scope.iter().cloned().collect())
                        .unwrap_or_default();
                    let set = n.scope.get_or_insert(base);
                    if !set.remove(&id) {
                        set.insert(id.clone());
                    }
                }),
        );
    }
    let count = picked.len();
    let save = row()
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .px(12.0)
        .center_y()
        .fill(p.bar)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
        .child(
            text(match count {
                0 => "None ticked".to_string(),
                1 => "1 session".to_string(),
                n => format!("{n} sessions"),
            })
            .font(SMALL)
            .color(p.text3),
        )
        .child(el().grow(1.0))
        .children((!state.scope.is_empty()).then(|| {
            button(p, "scope-cancel", "Cancel", false).on_press(|n: &mut Navigator| n.scope = None)
        }))
        .child(
            primary(p, "scope-save", "Save").on_press(|n: &mut Navigator| {
                let mut trees: Vec<String> = n
                    .scope
                    .clone()
                    .unwrap_or_else(|| {
                        n.feed
                            .state
                            .as_ref()
                            .map(|s| s.scope.iter().cloned().collect())
                            .unwrap_or_default()
                    })
                    .into_iter()
                    .collect();
                trees.sort();
                n.ask(NavRequest::SetScope { trees });
                n.scope = None;
            }),
        );
    col()
        .key("nav-scope-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(
            col()
                .key("nav-scope-list")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(list),
        )
        .child(save)
}

/// The navigator's last reply (or the whole conversation), and the box.
fn bottom(n: &Navigator, p: &Pal) -> El {
    let state = n.feed.state.as_ref().expect("checked");
    let mut strip = col()
        .key("nav-reply")
        .w_full()
        .gap(6.0)
        .padding(10.0)
        .px(12.0)
        .fill(p.card)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border);
    let last = state.chat.iter().rev().find(|c| c.from != "user");
    let head = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            row()
                .key("nav-reply-fold")
                .gap(6.0)
                .center_y()
                .cursor(Cursor::Pointer)
                .role("button")
                .label("Fold the reply")
                .child(
                    icon(
                        if n.reply_open {
                            &CHEVRON_DOWN
                        } else {
                            &CHEVRON_RIGHT
                        },
                        14.0,
                    )
                    .color(p.text3),
                )
                .child(
                    text(if n.chat_open {
                        "Conversation"
                    } else {
                        "Navigator"
                    })
                    .font(UI_STRONG)
                    .color(p.text2),
                )
                .on_press(|n: &mut Navigator| n.reply_open = !n.reply_open),
        )
        .children(state.busy.then(|| {
            text(
                state
                    .activity
                    .clone()
                    .unwrap_or_else(|| "Working\u{2026}".into()),
            )
            .font(SMALL)
            .color(p.accent)
        }))
        .child(el().grow(1.0))
        .children(last.map(|l| text(age(n.feed.now - l.at)).font(SMALL).color(p.text3)))
        .children((!state.chat.is_empty()).then(|| {
            link(
                p,
                "nav-chat".into(),
                if n.chat_open {
                    "Last reply"
                } else {
                    "Whole conversation"
                },
            )
            .on_press(|n: &mut Navigator| {
                n.chat_open = !n.chat_open;
                n.reply_open = true;
            })
        }));
    strip = strip.child(head);
    if let Some(e) = &state.error {
        strip = strip.child(
            text(e.clone())
                .font(SMALL)
                .color(p.danger)
                .wrap()
                .padding(6.0)
                .radius(6.0)
                .fill(p.danger.alpha(0.1)),
        );
    }
    if n.reply_open {
        let md = p.markdown();
        let content = if n.chat_open {
            let mut c = col().w_full().gap(10.0);
            for m in &state.chat {
                let you = m.from == "user";
                c = c.child(
                    col()
                        .w_full()
                        .gap(2.0)
                        .child(
                            text(if you { "You" } else { "Navigator" })
                                .font(TAG)
                                .color(if you { p.text3 } else { p.accent }),
                        )
                        .child(Markdown::new(m.text.clone()).render(&md).w_full()),
                );
            }
            c
        } else {
            col().w_full().child(match last {
                Some(l) => Markdown::new(l.text.clone()).render(&md).w_full(),
                None => text("Nothing said yet.").font(UI).color(p.text3),
            })
        };
        strip = strip.child(
            col()
                .key("nav-reply-scroll")
                .w_full()
                .max_h(if n.chat_open { 420.0 } else { 220.0 })
                .scroll(ScrollSpec::default())
                .child(content),
        );
    }
    let update_label = match state.changed {
        0 => "Update".to_string(),
        c => format!("Update ({c})"),
    };
    let mut actions = row().gap(8.0).center_y();
    if state.busy {
        actions = actions.child(
            button(p, "nav-stop", "Stop", false)
                .on_press(|n: &mut Navigator| n.ask(NavRequest::Stop)),
        );
    } else {
        actions = actions.child(
            button(p, "nav-update", &update_label, state.changed > 0)
                .help("Have the navigator read what changed and reorganize")
                .on_press(|n: &mut Navigator| n.ask(NavRequest::Update)),
        );
    }
    actions = actions.child(
        primary(p, "nav-send", "Send").on_press_tx(|n: &mut Navigator, tx: &mut Tx| send(n, tx)),
    );
    let input = row()
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .px(12.0)
        .items_end()
        .fill(p.bar)
        .child(
            col()
                .key("nav-input-scroll")
                .grow(1.0)
                .min_w(0.0)
                .max_h(200.0)
                .padding(8.0)
                .radius(10.0)
                .fill(p.card)
                .border(1.0, p.border)
                .scroll(ScrollSpec::default())
                .child(
                    text_input(&n.input, INPUT)
                        .key(INPUT_KEY)
                        .label("Tell the navigator")
                        .placeholder(
                            "Tell the navigator something: a goal, a correction, a question\u{2026}",
                            p.text3,
                        )
                        .w_full()
                        .min_h(44.0)
                        .on_edit(|n: &mut Navigator| &mut n.input)
                        .on_submit(send),
                ),
        )
        .child(actions);
    col().w_full().child(strip).child(input)
}

fn send(n: &mut Navigator, tx: &mut Tx) {
    let text = n.input.text.trim().to_string();
    if text.is_empty() {
        return;
    }
    n.ask(NavRequest::Say { text });
    n.input = TextEdit::new("");
    n.chat_open = false;
    n.reply_open = true;
    tx.focus(INPUT_KEY, false);
}

/// Between frames: scrolls to the node to show.
pub fn poll(n: &mut Navigator, _now: f64, tx: &mut Tx) -> bool {
    if let Some(id) = n.reveal.take() {
        tx.scroll_into_view_in(OUTLINE, NODE_KEY(&id));
        return true;
    }
    false
}
