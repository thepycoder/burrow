//! Drawing the map, and what its controls do.
//!
//! Three levels of detail by zoom: far out, each group is a soft cloud with
//! a dot per tree and its name, badges and age on top; nearer, a few words
//! per topic show and the trees are plain cards; near, the cards say what they are
//! (a root's title, a branch's passage) and their gist, and a waiting one
//! has Allow and Deny. Names and briefs keep their size on screen at every
//! zoom; cards zoom with the map.

use std::collections::HashSet;
use std::time::Duration;

use burrow_protocol::{ClientMsg, ThreadState, palette};
use rune::{
    Chord, ChordKey, ChordMod, Color, Cursor, Cx, El, Key, KeyEvent, LoopSpec, PointerPress, Shape,
    TextEdit, TextStyle, Tx, canvas, col, el, row, text, text_input,
};
use rune_kit::{Kit, Menu, MenuItem, PaletteSeed};

use crate::feed::{Group, Node, Shade};
use crate::layout::{CARD_H, CARD_W, Camera, Card, GroupPlace};
use crate::{Action, Canvas, Request};

/// The search field's key.
pub const SEARCH_KEY: &str = "map-search";
const PANE: &str = "map-pane";
const MENU: &str = "map-menu";

/// A card's key, for tests.
#[allow(non_snake_case)]
pub fn CARD_KEY(id: &str) -> String {
    format!("card-{id}")
}

/// Below this zoom, trees are dots; from [`DETAIL`] on, cards say what
/// they are.
const FAR: f32 = 0.16;
const DETAIL: f32 = 0.5;
const MIN_SCALE: f32 = 0.01;
const MAX_SCALE: f32 = 2.5;

const TITLE: TextStyle = TextStyle::new(13.0, 560.0);
const GIST: TextStyle = TextStyle::new(12.0, 430.0);
const QUOTE: TextStyle = TextStyle::new(12.5, 500.0).italic();
const UI: TextStyle = TextStyle::new(13.0, 450.0);
const UI_STRONG: TextStyle = TextStyle::new(13.0, 600.0);

/// The map's colours, the same as Burrow's own theme.
#[derive(Clone, Copy)]
pub(crate) struct Pal {
    dark: bool,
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
}

pub(crate) fn rgb(c: u32) -> Color {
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
                dark,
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
            }
        } else {
            Pal {
                dark,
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
            }
        }
    }

    fn kit(&self) -> Kit {
        Kit::from_palette(PaletteSeed {
            bg: self.card,
            fg: self.text,
            accent: self.accent,
        })
    }

    /// A thread's colour: its own once it has one, else its state's.
    fn thread(&self, n: &Node) -> Color {
        let own = n.color.as_deref().and_then(palette::swatch);
        match (n.state, own) {
            (ThreadState::Error, _) => self.danger,
            (ThreadState::Idle, Some(sw)) => rgb(if self.dark { sw.dark } else { sw.light }),
            _ => rgb(if self.dark {
                palette::PENDING_DARK
            } else {
                palette::PENDING_LIGHT
            }),
        }
    }

    /// A group's cloud: a swatch of the palette picked by its key.
    fn group(&self, key: &str) -> Color {
        let h = key
            .bytes()
            .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
        let sw = &palette::PALETTE[h as usize % palette::PALETTE.len()];
        rgb(if self.dark { sw.dark } else { sw.light })
    }
}

/// How strongly a group draws.
fn strength(shade: Shade) -> f32 {
    match shade {
        Shade::Hot => 1.0,
        Shade::Earlier => 0.6,
        Shade::Loose => 0.45,
        Shade::Quiet => 0.28,
    }
}

/// "now", "12m", "5h", "3d".
fn age(ms: i64) -> String {
    match ms.max(0) / 60_000 {
        0 => "now".into(),
        m if m < 60 => format!("{m}m"),
        m if m < 48 * 60 => format!("{}h", m / 60),
        m => format!("{}d", m / (24 * 60)),
    }
}

fn circle(c: [f32; 2], r: f32) -> Vec<[f32; 2]> {
    const N: usize = 28;
    (0..N)
        .map(|i| {
            let a = i as f32 / N as f32 * std::f32::consts::TAU;
            [c[0] + r * a.cos(), c[1] + r * a.sin()]
        })
        .collect()
}

pub fn view(c: &Canvas, cx: &mut Cx<Canvas>) -> El {
    let p = Pal::new(c.feed.dark.unwrap_or_else(|| cx.system_dark()));
    let pane = cx.layout_size(PANE).unwrap_or([1100.0, 760.0]);
    c.pane.set(pane);
    let mut layer = Vec::new();
    let base = col()
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(toolbar(c, &p))
        .child(if c.feed.groups.is_empty() {
            el().key("map-body")
                .w_full()
                .grow(1.0)
                .center()
                .child(text("Waiting for Burrow\u{2026}").font(UI).color(p.text3))
        } else {
            el().key("map-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(map(c, &p, pane))
        });
    menu(c, &p, &mut layer);
    rune_kit::root(base, layer)
}

fn toolbar(c: &Canvas, p: &Pal) -> El {
    let button = |key: &str, label: &str, on: bool| {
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
    };
    let mut bar = row()
        .w_full()
        .gap(8.0)
        .padding(8.0)
        .px(12.0)
        .center_y()
        .fill(p.bar)
        .child(text("Burrow map").font(UI_STRONG).color(p.text));
    match &c.search {
        Some(q) => {
            let matches = c.matched().map(|m| m.len());
            bar = bar.child(
                row()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(8.0)
                    .padding(5.0)
                    .px(10.0)
                    .radius(8.0)
                    .fill(p.card)
                    .border(1.0, p.border)
                    .center_y()
                    .child(
                        text_input(q, UI)
                            .key(SEARCH_KEY)
                            .label("Search the map")
                            .placeholder("Search sessions and topics", p.text3)
                            .grow(1.0)
                            .min_w(0.0)
                            .on_edit(|c: &mut Canvas| {
                                c.search.get_or_insert_with(|| TextEdit::new(""))
                            })
                            .on_submit(|c: &mut Canvas, tx: &mut Tx| {
                                let first = c.matched_order().into_iter().next();
                                if let Some(id) = first {
                                    c.go_to(&id, true, tx);
                                    c.act(Action::Open(id));
                                }
                            })
                            .on_escape(|c: &mut Canvas, _tx: &mut Tx| close_search(c)),
                    )
                    .children(matches.map(|n| {
                        text(match n {
                            1 => "1 match".to_string(),
                            n => format!("{n} matches"),
                        })
                        .font(GIST)
                        .color(p.text3)
                    })),
            );
        }
        None => {
            bar = bar.child(el().grow(1.0)).child(
                button("map-search-open", "Search  Ctrl+F", false)
                    .on_press_tx(|c: &mut Canvas, tx: &mut Tx| open_search(c, tx)),
            );
        }
    }
    bar.child(
        button("map-zones", "Zones", !c.places.clouds)
            .help("Zones: active and newest in the middle, a line round each topic. Off: a cloud per topic")
            .on_press_tx(|c: &mut Canvas, _tx: &mut Tx| {
                c.places.clouds = !c.places.clouds;
                c.places.save();
                c.relayout();
            }),
    )
    .child(
        button("map-zoom-out", "\u{2212}", false)
            .help("Zoom out (wheel, -)")
            .on_press_tx(|c: &mut Canvas, tx: &mut Tx| c.zoom.zoom_by(0.5, tx)),
    )
    .child(
        button("map-zoom-in", "+", false)
            .help("Zoom in (wheel, +)")
            .on_press_tx(|c: &mut Canvas, tx: &mut Tx| c.zoom.zoom_by(2.0, tx)),
    )
    .child(
        button("map-fit", "All", false)
            .help("Everything at once (0)")
            .on_press_tx(|c: &mut Canvas, tx: &mut Tx| c.zoom.fit(tx)),
    )
    .child(
        button("map-follow", "Follow", c.follow)
            .help("Move the map to the thread your Burrow window opens")
            .on_press_tx(|c: &mut Canvas, tx: &mut Tx| {
                c.follow = !c.follow;
                if c.follow
                    && let Some(id) = c.feed.focus.clone()
                {
                    c.go_to(&id, false, tx);
                }
            }),
    )
}

fn open_search(c: &mut Canvas, tx: &mut Tx) {
    if c.search.is_none() {
        c.search = Some(TextEdit::new(""));
    }
    tx.focus(SEARCH_KEY, false);
}

fn close_search(c: &mut Canvas) {
    c.search = None;
    c.matches = None;
    c.asked.clear();
}

/// The plane itself.
fn map(c: &Canvas, p: &Pal, pane: [f32; 2]) -> El {
    let extent = c.layout.extent;
    let size = 2.0 * extent;
    let scale = c.zoom.scale();
    let matched = c.matched();
    let content = el()
        .size(size, size)
        .child(
            canvas(backdrop(c, p, extent, scale, matched.as_ref()))
                .size(size, size)
                .absolute(0.0, 0.0),
        )
        .children(if scale >= FAR {
            cards(c, p, extent, scale >= DETAIL, matched.as_ref())
        } else {
            Vec::new()
        })
        .children(labels(c, p, extent, scale, matched.as_ref()));
    rune_kit::Canvas::new(|c: &mut Canvas| &mut c.zoom, [size, size], content)
        .key(PANE)
        .label("Map of every topic and session")
        .min_scale(MIN_SCALE)
        .max_scale(MAX_SCALE)
        .padding(40.0)
        .build(&c.zoom, pane)
        // A plain wheel (or two-finger scroll) zooms about the pointer
        // instead of panning; dragging, also with the middle button, pans.
        .pointer_buttons([rune::PointerButton::Middle])
        .on_wheel(|c: &mut Canvas, e: rune::WheelEvent, tx: &mut Tx| {
            if e.dy != 0.0 {
                let f = rune_kit::image_zoom::math::wheel_zoom_factor(-e.dy);
                c.zoom.zoom_at(c.zoom.scale() * f, [e.x, e.y], tx);
            }
            true
        })
}

/// The clouds, the lines between cards, and far out the trees as dots.
fn backdrop(
    c: &Canvas,
    p: &Pal,
    extent: f32,
    scale: f32,
    matched: Option<&HashSet<&str>>,
) -> Shape {
    let at = |q: [f32; 2]| [q[0] + extent, q[1] + extent];
    let mut shape = Shape::new();
    let groups = || {
        c.feed
            .groups
            .iter()
            .filter_map(|g| Some((g, c.layout.group(&g.key)?)))
    };
    // The clouds: a soft glow over the group, thicker towards its middle,
    // and a faint halo round each tree that gives it its shape. Fainter
    // close up, where the cards matter.
    let near = if scale >= DETAIL { 0.45 } else { 1.0 };
    // Zones: a drawn line round each group, in its colour.
    for (key, lines) in &c.layout.outlines {
        let Some(g) = c.feed.groups.iter().find(|g| &g.key == key) else {
            continue;
        };
        let k = strength(g.shade).max(0.5) * if dimmed(g, matched) { 0.3 } else { 1.0 };
        let hue = p.group(key);
        let width = (2.2 / scale).clamp(1.5, 40.0);
        for l in lines {
            shape = shape.stroke(l.iter().map(|q| at(*q)).collect::<Vec<_>>(), width, hue.alpha(0.75 * k));
        }
    }
    for (g, place) in groups() {
        if g.shade == Shade::Loose || !c.places.clouds {
            continue;
        }
        let k = near * strength(g.shade) * if dimmed(g, matched) { 0.3 } else { 1.0 };
        let hue = p.group(&g.key);
        for ring in [1.0, 0.8, 0.6, 0.4] {
            shape = shape.fill(
                circle(at(place.center), place.radius * ring),
                hue.alpha(0.03 * k),
            );
        }
        for (mid, _, n) in &place.trees {
            let r = 120.0 + 40.0 * (*n as f32).sqrt();
            shape = shape.fill(circle(at(*mid), r), hue.alpha(0.025 * k));
        }
    }
    // A glow behind every running or waiting card, so live work is found
    // at any zoom.
    for (_, _, n, card) in nodes(c) {
        if matches!(n.state, ThreadState::Running | ThreadState::NeedsInput) {
            let mid = at([card.at[0] + CARD_W / 2.0, card.at[1] + CARD_H / 2.0]);
            let glow = if n.state == ThreadState::NeedsInput { p.text } else { p.accent };
            let base = (CARD_W * 0.7).max(40.0 / scale);
            for (ring, a) in [(1.0, 0.10), (0.7, 0.14), (0.45, 0.2)] {
                shape = shape.fill(circle(mid, base * ring), glow.alpha(a));
            }
        }
    }
    if scale < FAR {
        // Far out: a dot per tree.
        for (g, place) in groups() {
            let k = strength(g.shade);
            for ((mid, id, n), tree) in place.trees.iter().zip(&g.trees) {
                let on = matched.is_none_or(|m| tree_matches(tree, m));
                let r = 26.0 + 10.0 * (*n as f32).sqrt();
                let col = p.thread(tree).alpha(if on { k.max(0.35) } else { 0.12 });
                shape = shape.fill(circle(at(*mid), r), col);
                if c.feed.focus.as_deref().is_some_and(|f| contains(tree, f)) {
                    shape = shape.stroke_with(
                        circle(at(*mid), r + 18.0),
                        true,
                        3.0 / scale,
                        rune::LineCap::Butt,
                        p.accent,
                    );
                } else if tree_waits(tree) {
                    shape = shape.stroke_with(
                        circle(at(*mid), r + 10.0),
                        true,
                        2.0 / scale,
                        rune::LineCap::Butt,
                        p.text,
                    );
                }
                let _ = id;
            }
        }
        return shape;
    }
    // Nearer: the lines from each card to its branches.
    let line = p.text3.alpha(0.6);
    let width = (1.4 / scale).min(4.0);
    for card in &c.layout.cards {
        let Some(parent) = card.parent.as_deref().and_then(|id| c.layout.card(id)) else {
            continue;
        };
        let from = at([parent.at[0] + 12.0, parent.at[1] + CARD_H]);
        let to = at([card.at[0], card.at[1] + CARD_H / 2.0]);
        shape = shape.stroke(vec![from, [from[0], to[1]], to], width, line);
    }
    shape
}

fn contains(n: &Node, id: &str) -> bool {
    n.id == id || n.children.iter().any(|c| contains(c, id))
}

fn tree_waits(n: &Node) -> bool {
    n.state == ThreadState::NeedsInput || n.children.iter().any(tree_waits)
}

fn tree_matches(n: &Node, m: &HashSet<&str>) -> bool {
    m.contains(n.id.as_str())
}

fn dimmed(g: &Group, matched: Option<&HashSet<&str>>) -> bool {
    matched.is_some_and(|m| !g.trees.iter().any(|t| tree_matches(t, m)))
}

/// Every thread of the map with its card's place and its group.
fn nodes(c: &Canvas) -> Vec<(&Group, &Node, &Node, &Card)> {
    let mut out = Vec::new();
    for g in &c.feed.groups {
        for tree in &g.trees {
            let mut all = Vec::new();
            tree.walk(&mut all);
            for n in all {
                if let Some(card) = c.layout.card(&n.id) {
                    out.push((g, tree, n, card));
                }
            }
        }
    }
    out
}

fn cards(
    c: &Canvas,
    p: &Pal,
    extent: f32,
    detail: bool,
    matched: Option<&HashSet<&str>>,
) -> Vec<El> {
    // Only the cards on screen (and a margin), so a big map stays quick.
    let v = c.pane.get();
    let m = 300.0;
    let seen = |card: &Card| {
        let a = c
            .zoom
            .to_viewport([card.at[0] + extent, card.at[1] + extent]);
        let b = c
            .zoom
            .to_viewport([card.at[0] + extent + CARD_W, card.at[1] + extent + CARD_H]);
        v == [0.0, 0.0] || (b[0] >= -m && b[1] >= -m && a[0] <= v[0] + m && a[1] <= v[1] + m)
    };
    nodes(c)
        .into_iter()
        .filter(|(_, _, _, card)| seen(card))
        .map(|(g, tree, n, card)| {
            let on = matched.is_none_or(|m| tree_matches(tree, m));
            // Running or waiting cards stand out at full strength, whatever
            // their group's shade.
            let live = matches!(n.state, ThreadState::Running | ThreadState::NeedsInput);
            let k = if live { 1.0 } else { strength(g.shade).max(0.4) }
                * if on { 1.0 } else { 0.25 };
            card_el(c, p, n, card, extent, detail).opacity(k)
        })
        .collect()
}

fn card_el(c: &Canvas, p: &Pal, n: &Node, card: &Card, extent: f32, detail: bool) -> El {
    let focused = c.feed.focus.as_deref() == Some(n.id.as_str());
    let color = p.thread(n);
    let open = n.id.clone();
    let menu = n.id.clone();
    let mut e = row()
        .key(CARD_KEY(&n.id))
        .absolute(card.at[0] + extent, card.at[1] + extent)
        .size(CARD_W, CARD_H)
        .radius(10.0)
        .fill(p.card)
        .border(
            match (focused, n.state) {
                (true, _) => 2.0,
                (_, ThreadState::Running | ThreadState::NeedsInput) => 2.5,
                _ => 1.0,
            },
            match (focused, n.state) {
                (true, _) => p.accent,
                (_, ThreadState::NeedsInput) => p.text,
                (_, ThreadState::Running) => color,
                _ => p.border,
            },
        )
        .clip_soft(10.0)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(if n.title.is_empty() {
            n.quote.clone().unwrap_or_default()
        } else {
            n.title.clone()
        })
        .on_press_tx(move |c: &mut Canvas, _tx: &mut Tx| c.act(Action::Open(open.clone())))
        .on_secondary_press(move |c: &mut Canvas, at: PointerPress, _tx: &mut Tx| {
            c.menu = Some((menu.clone(), (at.x, at.y)));
        })
        .child(el().w(5.0).h_full().fill(color));
    if !detail {
        return e;
    }
    let mut body = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .gap(3.0)
        .padding(6.0)
        .px(9.0)
        .justify_center();
    let mut head = row().w_full().gap(6.0).center_y().child(marker(n, p));
    head = match (&n.quote, n.title.is_empty()) {
        (Some(q), true) => head.child(
            text(format!("\u{201c}{q}\u{201d}"))
                .font(QUOTE)
                .color(p.text)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        ),
        _ => head.child(
            text(n.title.clone())
                .font(TITLE)
                .color(p.text)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        ),
    };
    if n.pinned {
        head = head.child(text("\u{2605}").font(GIST).color(p.accent));
    }
    body = body.child(head);
    if let Some((req, what)) = &n.permission {
        let (allow, deny) = ((n.id.clone(), req.clone()), (n.id.clone(), req.clone()));
        body = body.child(
            row()
                .w_full()
                .gap(5.0)
                .center_y()
                .child(
                    text(what.clone())
                        .font(GIST)
                        .color(p.text2)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    small_button("Allow", &format!("allow-{}", n.id), p, true).on_press_tx(
                        move |c: &mut Canvas, _tx: &mut Tx| c.answer(&allow.0, &allow.1, true),
                    ),
                )
                .child(
                    small_button("Deny", &format!("deny-{}", n.id), p, false).on_press_tx(
                        move |c: &mut Canvas, _tx: &mut Tx| c.answer(&deny.0, &deny.1, false),
                    ),
                ),
        );
    } else {
        let gist = n.gist.clone().unwrap_or_else(|| {
            if n.quote.is_some() && !n.title.is_empty() {
                format!("\u{201c}{}\u{201d}", n.quote.clone().unwrap_or_default())
            } else {
                String::new()
            }
        });
        body = body.child(text(gist).font(GIST).color(p.text2).max_lines(2).w_full());
    }
    e = e.child(body);
    e
}

fn small_button(label: &str, key: &str, p: &Pal, primary: bool) -> El {
    let e = text(label.to_string())
        .key(key.to_string())
        .font(TextStyle::new(11.5, 600.0))
        .padding(2.0)
        .px(7.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string());
    if primary {
        e.fill(p.accent).color(p.on_accent)
    } else {
        e.border(1.0, p.border).color(p.text2).hover_fill(p.hover)
    }
}

/// Running: a pulsing dot; waiting on the user: a ring; done and unread: an
/// accent dot; otherwise the thread's colour.
fn marker(n: &Node, p: &Pal) -> El {
    let size = 8.0;
    match n.state {
        ThreadState::Running => el()
            .size(size, size)
            .radius(size / 2.0)
            .fill(p.thread(n))
            .looping(LoopSpec::opacity(1.6, 0.0, 0.25, 1.0)),
        ThreadState::NeedsInput => el().size(size, size).radius(size / 2.0).border(1.5, p.text),
        _ if n.unread => el().size(size, size).radius(size / 2.0).fill(p.accent),
        _ => el().size(size, size).radius(size / 2.0).fill(p.thread(n)),
    }
}

/// Each group's name, badges and age; nearer, its brief. They keep their
/// size on screen.
fn labels(
    c: &Canvas,
    p: &Pal,
    extent: f32,
    scale: f32,
    matched: Option<&HashSet<&str>>,
) -> Vec<El> {
    let k = 1.0 / scale.max(MIN_SCALE);
    let now = crate::now_ms();
    let mut out = Vec::new();
    // The most current first; a name that would cover one already placed
    // waits for a closer zoom. Boxes in screen points, roughly.
    let mut order: Vec<&Group> = c.feed.groups.iter().collect();
    order.sort_by_key(|g| match g.shade {
        Shade::Hot => 0,
        Shade::Earlier => 1,
        Shade::Loose => 2,
        Shade::Quiet => 3,
    });
    let mut taken: Vec<[f32; 4]> = Vec::new();
    for g in order {
        let Some(place) = c.layout.group(&g.key) else {
            continue;
        };
        // Only while cards are blocks: close up they say it themselves.
        let mut lines = if (FAR..DETAIL).contains(&scale)
            && matches!(g.shade, Shade::Hot | Shade::Earlier)
        {
            g.brief.len()
        } else {
            0
        };
        // A label that would cover one already placed drops its brief, then
        // waits for a closer zoom. Zones put labels among the cards, so
        // there it is checked at every zoom. Boxes in screen points, roughly.
        if scale < DETAIL || place.label.is_some() {
            let size = if g.shade == Shade::Hot { 17.0 } else { 14.0 };
            let name_w = (g.name.chars().count() as f32 + 5.0) * size * 0.56;
            let fits = |n: usize, taken: &Vec<[f32; 4]>| {
                let w = if n > 0 { name_w.max(420.0) } else { name_w };
                let h = size * 1.5 + n as f32 * 18.0;
                let y = label_y(c, place, scale, k, n);
                let at = [anchor_x(place) * scale - w / 2.0, y * scale, w, h];
                let covers = taken.iter().any(|t| {
                    at[0] < t[0] + t[2]
                        && t[0] < at[0] + at[2]
                        && at[1] < t[1] + t[3]
                        && t[1] < at[1] + at[3]
                });
                (!covers).then_some(at)
            };
            match fits(lines, &taken).or_else(|| {
                lines = 0;
                fits(0, &taken)
            }) {
                Some(at) => taken.push(at),
                None => continue,
            }
        }
        let strong = strength(g.shade) * if dimmed(g, matched) { 0.35 } else { 1.0 };
        let name_size = if g.shade == Shade::Hot { 17.0 } else { 14.0 };
        let mut head = row().gap(6.0 * k).center_y().child(
            text(g.name.clone())
                .font(TextStyle::new(name_size * k, 650.0))
                .color(p.text.alpha(strong.max(0.45))),
        );
        if g.needs_input {
            head = head.child(
                el().size(9.0 * k, 9.0 * k)
                    .radius(4.5 * k)
                    .border(1.6 * k, p.text),
            );
        }
        if g.running {
            head = head.child(
                el().size(9.0 * k, 9.0 * k)
                    .radius(4.5 * k)
                    .fill(p.text2)
                    .looping(LoopSpec::opacity(1.6, 0.0, 0.25, 1.0)),
            );
        }
        if g.unread > 0 {
            head = head.child(
                text(g.unread.to_string())
                    .font(TextStyle::new(11.0 * k, 650.0))
                    .color(p.on_accent)
                    .fill(p.accent)
                    .padding(1.0 * k)
                    .px(5.0 * k)
                    .radius(7.0 * k),
            );
        }
        head = head.child(
            text(age(now - g.latest))
                .font(TextStyle::new(11.5 * k, 450.0))
                .color(p.text3.alpha(strong.max(0.5))),
        );
        let width = 420.0 * k;
        let mut label = col().w(width).gap(3.0 * k).items_center().child(head);
        for line in g.brief.iter().take(lines) {
            label = label.child(
                text(format!("\u{2022} {line}"))
                    .font(TextStyle::new(12.0 * k, 430.0))
                    .color(p.text2.alpha(strong))
                    .w(width)
                    .max_lines(1)
                    .align(rune::Align::Center),
            );
        }
        let y = label_y(c, place, scale, k, lines);
        let key = g.key.clone();
        out.push(
            label
                .key(format!("group-{}", g.key))
                .absolute(anchor_x(place) + extent - width / 2.0, y + extent)
                .cursor(Cursor::Pointer)
                .role("button")
                .label(g.name.clone())
                .on_press_tx(move |c: &mut Canvas, tx: &mut Tx| c.zoom_to_group(&key, tx)),
        );
    }
    out
}

/// Far out a group's name sits on its cloud; nearer, above its cards, with
/// its `lines` of brief between, so it grows upward and never covers them.
fn label_y(c: &Canvas, place: &GroupPlace, scale: f32, k: f32, lines: usize) -> f32 {
    if let Some(l) = place.label {
        return l[1] - lines as f32 * 18.0 * k;
    }
    if scale < FAR {
        return place.center[1] - 14.0 * k;
    }
    let ids: HashSet<&str> = c
        .feed
        .groups
        .iter()
        .find(|g| g.key == place.key)
        .map(|g| {
            let mut all = Vec::new();
            for t in &g.trees {
                t.walk(&mut all);
            }
            all.into_iter().map(|n| n.id.as_str()).collect()
        })
        .unwrap_or_default();
    let top = c
        .layout
        .cards
        .iter()
        .filter(|card| ids.contains(card.id.as_str()))
        .map(|card| card.at[1])
        .fold(place.center[1], f32::min);
    top - 30.0 * k - lines as f32 * 18.0 * k
}

fn anchor_x(place: &GroupPlace) -> f32 {
    place.label.map_or(place.center[0], |l| l[0])
}

/// A card's right-click menu: file its session under a topic.
fn menu(c: &Canvas, p: &Pal, layer: &mut Vec<El>) {
    let Some((id, (x, y))) = &c.menu else { return };
    let Some(root) = c
        .feed
        .groups
        .iter()
        .flat_map(|g| g.trees.iter().map(move |t| (g, t)))
        .find(|(_, t)| contains(t, id))
    else {
        return;
    };
    let (now, tree) = (root.0.key.as_str(), root.1.id.clone());
    let mut m = Menu::new(MENU)
        .open(true)
        .at(*x, *y)
        .min_width(220.0)
        .group_label("Move to topic")
        .on_close(|c: &mut Canvas| c.menu = None);
    let topic = |g: &Group| {
        let (thread, topic) = (tree.clone(), g.key.clone());
        MenuItem::new(g.name.clone())
            .key(format!("move-to-{}", g.key))
            .checked(g.key == now)
            .on_select(move |c: &mut Canvas| {
                c.menu = None;
                c.act(Action::Send(ClientMsg::SetTopic {
                    thread: thread.clone(),
                    topic: Some(topic.clone()),
                }));
            })
    };
    let topics = || c.feed.groups.iter().filter(|g| g.shade != Shade::Loose);
    for g in topics().filter(|g| g.shade != Shade::Quiet) {
        m = m.item(topic(g));
    }
    let quiet: Vec<&Group> = topics().filter(|g| g.shade == Shade::Quiet).collect();
    if !quiet.is_empty() {
        m = m.separator();
        for g in quiet {
            m = m.item(topic(g));
        }
    }
    m = m.separator();
    if now != crate::feed::LOOSE {
        let thread = tree.clone();
        m = m.item(MenuItem::new("No topic").key("move-to-none").on_select(
            move |c: &mut Canvas| {
                c.menu = None;
                c.act(Action::Send(ClientMsg::SetTopic {
                    thread: thread.clone(),
                    topic: None,
                }));
            },
        ));
    }
    let thread = tree.clone();
    m = m.item(
        MenuItem::new("New topic\u{2026}")
            .key("move-to-new")
            .on_select(move |c: &mut Canvas| {
                c.menu = None;
                c.act(Action::NewTopic(thread.clone()));
            }),
    );
    let _ = m.build(&p.kit(), layer);
}

const FIND: Chord = Chord::new(ChordKey::Char('f')).with(ChordMod::Primary);

pub fn on_key(c: &mut Canvas, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if FIND.matches(ev) {
        open_search(c, tx);
        return true;
    }
    if ev.key == Key::Escape && c.search.is_some() {
        close_search(c);
        return true;
    }
    false
}

impl Canvas {
    pub(crate) fn answer(&self, thread: &str, req: &str, allow: bool) {
        self.act(Action::Send(ClientMsg::AnswerPermission {
            thread: thread.to_string(),
            req_id: req.to_string(),
            allow,
            updated_input: None,
            message: None,
        }));
    }

    /// The search's matches, best first, as far as on the map.
    pub(crate) fn matched_order(&self) -> Vec<String> {
        let Some((_, ids)) = &self.matches else {
            return Vec::new();
        };
        if self.matched().is_none() {
            return Vec::new();
        }
        ids.iter()
            .filter(|id| self.layout.card(id).is_some())
            .cloned()
            .collect()
    }

    /// The pane's point in the middle, in map points from its top-left.
    fn middle(&self) -> [f32; 2] {
        let v = self.pane.get();
        [v[0] / 2.0, v[1] / 2.0]
    }

    /// Puts map point `q` (from the middle of everything) in the middle of
    /// the pane, at `scale` if given.
    fn center_on(&mut self, q: [f32; 2], scale: Option<f32>, tx: &mut Tx) {
        let mid = self.middle();
        if let Some(s) = scale {
            self.zoom.zoom_at(s, mid, tx);
        }
        let e = self.layout.extent;
        let target = [q[0] + e, q[1] + e];
        let now = self.zoom.to_viewport(target);
        self.zoom.pan_by([mid[0] - now[0], mid[1] - now[1]], tx);
    }

    /// Moves the view to thread `id`: always (`always`), or only when its
    /// card isn't on screen; at a zoom where cards say what they are.
    pub(crate) fn go_to(&mut self, id: &str, always: bool, tx: &mut Tx) {
        let Some(card) = self.layout.card(id).cloned() else {
            return;
        };
        let e = self.layout.extent;
        let scale = self.zoom.scale();
        let a = self.zoom.to_viewport([card.at[0] + e, card.at[1] + e]);
        let b = self
            .zoom
            .to_viewport([card.at[0] + e + CARD_W, card.at[1] + e + CARD_H]);
        let v = self.pane.get();
        let seen = a[0] >= 0.0 && a[1] >= 0.0 && b[0] <= v[0] && b[1] <= v[1];
        if seen && scale >= DETAIL && !always {
            return;
        }
        let mid = [card.at[0] + CARD_W / 2.0, card.at[1] + CARD_H / 2.0];
        self.center_on(mid, (scale < DETAIL).then_some(0.9), tx);
    }

    /// Zooms in on a group so its cards fill the pane (and say what they are).
    pub(crate) fn zoom_to_group(&mut self, key: &str, tx: &mut Tx) {
        let Some(g) = self.layout.group(key).cloned() else {
            return;
        };
        let v = self.pane.get();
        let fit = v[0].min(v[1]) / (2.0 * g.radius).max(1.0);
        self.center_on(g.center, Some(fit.clamp(DETAIL, 1.2)), tx);
    }

    /// The zoom: 1 is the cards' own size.
    pub fn zoom_scale(&self) -> f32 {
        self.zoom.scale()
    }

    /// Zooms in on group `key` (a topic's id, or [`crate::feed::LOOSE`]).
    pub fn zoom_to(&mut self, key: &str, tx: &mut Tx) {
        self.zoom_to_group(key, tx);
    }

    /// Zooms out to where groups are names and dots.
    pub fn zoom_out_fully(&mut self, tx: &mut Tx) {
        let mid = self.middle();
        self.zoom.zoom_at(FAR / 2.0, mid, tx);
    }

    /// Keeps the view for next time, now.
    pub(crate) fn save_view(&mut self) {
        if self.pane.get()[0] > 1.0 && !self.layout.cards.is_empty() && !self.restore {
            self.places.camera = Some(self.camera());
            self.places.save();
        }
        self.camera_dirty = None;
    }

    fn camera(&self) -> Camera {
        let e = self.layout.extent;
        let m = self.zoom.to_content(self.middle());
        Camera {
            scale: self.zoom.scale(),
            center: [m[0] - e, m[1] - e],
        }
    }
}

/// Between frames: puts back the last view, follows the Burrow window,
/// sends the search and keeps the view for next time.
pub fn poll(c: &mut Canvas, now: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    let laid_out = c.pane.get()[0] > 1.0 && !c.layout.cards.is_empty();
    if c.restore && laid_out {
        c.restore = false;
        if let Some(cam) = c.places.camera {
            c.center_on(cam.center, Some(cam.scale), tx);
            changed = true;
        }
    }
    if laid_out && let Some(id) = c.reveal.take() {
        c.go_to(&id, false, tx);
        changed = true;
    }
    let q = c
        .search
        .as_ref()
        .map(|q| q.text.trim().to_string())
        .unwrap_or_default();
    if let Some(ids) = c.answers.borrow_mut().take() {
        c.matches = Some((c.asked.clone(), ids));
        changed = true;
    }
    if q != c.asked {
        c.asked = q.clone();
        if !q.is_empty() {
            (c.dispatch)(Request::Search(q));
        } else {
            c.matches = None;
        }
        changed = true;
    }
    if laid_out && !c.restore {
        let cam = c.camera();
        let same = c.places.camera.is_some_and(|k| {
            (k.scale - cam.scale).abs() < 1e-3
                && (k.center[0] - cam.center[0]).abs() < 1.0
                && (k.center[1] - cam.center[1]).abs() < 1.0
        });
        if !same {
            match c.camera_dirty {
                None => {
                    c.camera_dirty = Some(now);
                    tx.wake_after(Duration::from_secs(2));
                }
                Some(at) if now - at >= 2.0 => {
                    c.camera_dirty = None;
                    c.places.camera = Some(cam);
                    c.places.save();
                }
                Some(_) => tx.wake_after(Duration::from_millis(500)),
            }
        }
    }
    changed
}
