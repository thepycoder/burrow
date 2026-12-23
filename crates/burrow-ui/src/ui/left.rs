//! Left bar (SPEC §6.5): Active across all trees, then the topics with their
//! latest trees (each collapsed by default), then New session / Import / Settings.

use super::theme::{self as th, ty};
use burrow_client::view::{self, Swatch, TopicKind};
use burrow_protocol::{ThreadState, backends};
use rune::{Cursor, El, ScrollSpec, Tx, col, el, icon, row, text, text_input};

use super::{MARKER, dot, icons, link, marker, menu, state_color, thread_color};
use crate::{Overlay, State, TopicForm};

fn section(label: &str, dark: bool) -> El {
    let t = th::theme(dark);
    text(label.to_string())
        .font(ty::SECTION)
        .color(t.text3)
        .padding(6.0)
        .px(8.0)
}

/// The trees of a topic or of the search list are built again only when
/// something they show changes. The version lists everything they read
/// besides what the caller adds: every thread (`threads_rev`), the focused
/// thread, the open subtrees and the theme. Their handlers capture only ids.
///
/// Trees with something running are built every time instead: a pulsing
/// marker in a reused subtree costs a full paint per step, where on its own
/// Rune redraws just the marker.
fn trees_memo(
    s: &State,
    id: String,
    running: bool,
    version: impl std::hash::Hash,
    dark: bool,
    build: impl FnOnce() -> El,
) -> El {
    if running {
        return build();
    }
    let version = (
        version,
        s.model.threads_rev(),
        s.focused(),
        &s.expanded,
        dark,
    );
    rune::memo(id, version, build)
}

/// `touch`: the pointer can't hover (a phone, a tablet), so row actions
/// show at rest.
pub fn bar(s: &State, dark: bool, touch: bool) -> El {
    let t = th::theme(dark);
    let mut list = col().w_full().gap(4.0);

    // Logo, name and New session.
    let header = row()
        .w_full()
        .gap(9.0)
        .padding(4.0)
        .px(6.0)
        .center_y()
        .child(icon(&icons::LOGO, 24.0))
        .child(match &s.remote {
            // A window on another machine says which, under the name.
            Some(r) => col()
                .grow(1.0)
                .min_w(0.0)
                .child(text("Burrow").font(ty::TITLE).color(t.text))
                .child(
                    row()
                        .gap(4.0)
                        .center_y()
                        .child(icon(&icons::SERVER, 12.0).color(t.text_secondary))
                        .child(
                            text(r.host.clone())
                                .key("remote-host")
                                .font(ty::SMALL)
                                .color(t.text_secondary)
                                .truncate(),
                        ),
                ),
            None => text("Burrow").font(ty::TITLE).color(t.text).grow(1.0),
        })
        .child(
            th::icon_button(&icons::SIDEBAR, "Hide sidebar", "hide-left", &t).on_press(
                |s: &mut State| {
                    s.left_open = false;
                    s.drawer = false;
                },
            ),
        );
    // Side by side, so the lists below start higher.
    let top_button = |key: &str, label: &str, mark: El| {
        row()
            .key(key.to_string())
            .gap(7.0)
            .padding(7.0)
            .px(8.0)
            .radius(10.0)
            .center_y()
            .hover_fill(t.hover)
            .cursor(Cursor::Pointer)
            .role("button")
            .label(label.to_string())
            .child(mark)
            .child(text(label.to_string()).font(ty::UI_STRONG).color(t.text))
    };
    let new_session = top_button(
        "new-session",
        "New session",
        el().size(22.0, 22.0)
            .radius(11.0)
            .center()
            .fill(t.accent)
            .child(icon(&icons::PLUS, 14.0).color(t.on_accent)),
    )
    .on_press_tx(|s: &mut State, tx: &mut Tx| s.begin_new_session(None, tx));
    let mut overview = top_button(
        "overview-open",
        "Overview",
        icon(&icons::OVERVIEW, 17.0).color(t.text_secondary),
    )
    .help("Every topic at a glance (Ctrl+Shift+O)")
    .on_press(|s: &mut State| s.show_overview());
    // Where the page shows: nothing is focused, composed or opening.
    if s.focused().is_none() && s.new_root.is_none() && s.opening.is_none() {
        overview = overview.fill(t.raised);
    }

    let mut filter = row()
        .w_full()
        .gap(7.0)
        .padding(7.0)
        .px(10.0)
        .radius(10.0)
        .center_y()
        .fill(t.raised)
        .child(icon(&icons::SEARCH, 15.0).color(t.text3))
        .child(
            text_input(&s.tree_filter, ty::UI)
                .key("tree-filter")
                .label("Filter sessions")
                .placeholder("Search sessions", t.text3)
                .grow(1.0)
                .min_w(0.0)
                .on_edit(|s: &mut State| &mut s.tree_filter)
                .on_escape(|s: &mut State, _tx: &mut Tx| s.tree_filter.clear()),
        );
    if !s.tree_filter.text.is_empty() {
        filter = filter.child(
            el().key("tree-filter-clear")
                .size(18.0, 18.0)
                .radius(6.0)
                .center()
                .hover_fill(t.card_border)
                .cursor(Cursor::Pointer)
                .role("button")
                .label("Clear the search")
                .help("Clear the search")
                .child(icon(&icons::CLOSE, 13.0).color(t.text_secondary))
                .on_press_tx(|s: &mut State, tx: &mut Tx| {
                    s.tree_filter.clear();
                    tx.focus("tree-filter", false);
                }),
        );
    }

    let active = view::active_rows(&s.model);
    if !active.is_empty() {
        list = list.child(section("ACTIVE", dark));
    }
    for r in active {
        let color = match &r.swatch {
            Swatch::Color(k) => super::swatch_rgb(Some(k), dark).unwrap_or(t.separator),
            Swatch::State(st) => state_color(*st, dark),
        };
        let mut sw = dot(color, 8.0);
        if r.state == ThreadState::Running {
            sw = sw.looping(MARKER.spec());
        } else if r.state == ThreadState::NeedsInput {
            sw = el().size(8.0, 8.0).radius(4.0).border(1.5, t.text);
        }
        let id = r.thread_id.clone();
        list = list.child(
            row()
                .key(format!("active-{}", r.thread_id))
                .w_full()
                .gap(9.0)
                .padding(6.0)
                .px(8.0)
                .radius(8.0)
                .center_y()
                .hover_fill(t.hover)
                .cursor(Cursor::Pointer)
                .child(sw)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .child(text(r.label.clone()).font(ty::UI).color(t.text).truncate())
                        .child(
                            text(r.tree_title.clone())
                                .font(ty::SMALL)
                                .color(t.text3)
                                .truncate(),
                        ),
                )
                // SPEC §6.5: open the *parent* at the highlight, with a flash.
                .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                    let target = s.nav.open_from_active(&s.model, &id);
                    s.go(target, tx);
                }),
        );
    }

    let query = s.tree_filter.text.trim().to_string();
    // Above the topics, so a read thread can't get lost. A search shows its
    // matches instead.
    if query.is_empty() {
        let pinned = view::todo_rows(&s.model);
        if !pinned.is_empty() {
            list = list
                .child(el().h(8.0))
                .child(section(&format!("PINNED ({})", pinned.len()), dark));
        }
        for r in &pinned {
            let id = r.thread_id.clone();
            let unpin = row_action(&icons::PIN, "Unpin", format!("unpin-{id}"), touch, &t)
                .on_press(move |s: &mut State| s.set_todo(&id, false));
            list = list.child(thread_row(s, "pinned", r, dark).child(unpin));
        }
        // To swap between what the user is working on: also what is listed
        // above already.
        let recent = view::recent_rows(&s.model);
        if !recent.is_empty() {
            list = list.child(el().h(8.0)).child(section("RECENT", dark));
        }
        for r in &recent {
            list = list.child(thread_row(s, "recent", r, dark));
        }
    }

    if !query.is_empty() {
        let now = super::overlays::now_ms();
        let found = view::search_groups(&s.model, &query, now);
        let count: usize = found.iter().map(|g| g.trees.len()).sum();
        list = list
            .child(el().h(8.0))
            .child(section(&format!("MATCHES ({count})"), dark));
        if found.is_empty() {
            list = list.child(
                text("No session matches.")
                    .font(ty::UI)
                    .color(t.text_secondary)
                    .padding(4.0),
            );
        }
        let running = found.iter().any(|g| g.any_running);
        list = list.child(trees_memo(
            s,
            "matches".into(),
            running,
            // The topics' names and which list all, and the ages by the
            // minute.
            (
                &query,
                touch,
                now / 60_000,
                found
                    .iter()
                    .map(|g| (&g.name, s.all_topics.contains(g.kind.key())))
                    .collect::<Vec<_>>(),
            ),
            dark,
            || {
                let mut matches = col().w_full().gap(4.0);
                for g in &found {
                    let all = s.all_topics.contains(g.kind.key());
                    matches = matches.child(match_heading(g, dark));
                    for tree in g.shown_first(all, TOPIC_MATCHES).take(ALL_TREES) {
                        matches = matches.child(tree_row(s, tree, 0, Some(now), touch, dark));
                    }
                    let more = more_link(s, g, TOPIC_MATCHES, dark);
                    matches = matches.children(more.map(|l| l.px(26.0)));
                }
                matches
            },
        ));
    } else {
        let groups = view::topics(&s.model, super::overlays::now_ms());
        list = list.child(el().h(8.0)).child(
            row()
                .w_full()
                .center_y()
                .hover_group()
                .child(section("HOT TOPICS", dark).grow(1.0))
                .child(
                    row_action(&icons::PLUS, "New topic", "new-topic".into(), touch, &t)
                        .on_press_tx(|s: &mut State, tx: &mut Tx| {
                            s.name_topic(TopicForm::New(None), tx)
                        }),
                ),
        );
        if groups.is_empty() {
            list = list.child(
                text("No sessions yet.")
                    .font(ty::UI)
                    .color(t.text_secondary)
                    .padding(4.0),
            );
        }
        let block = |g: &view::TopicGroup| {
            let key = g.kind.key();
            let open = topic_open(s, g);
            let all = s.all_topics.contains(key);
            trees_memo(
                s,
                format!("topic-block-{key}"),
                g.any_running,
                // Which trees show can change with the day alone.
                (open, all, touch, g.shown(all).count()),
                dark,
                || topic_block(s, g, open, all, touch, dark),
            )
        };
        // By recency: the topics the user is in, sessions without one, the
        // other topics, the quiet ones.
        let (quiet, lively): (Vec<_>, Vec<_>) = groups.iter().partition(|g| g.quiet);
        let (top, rest): (Vec<_>, Vec<_>) = lively
            .into_iter()
            .partition(|g| g.hot || g.kind == TopicKind::Loose);
        list = list.children(top.into_iter().map(block));
        let (imported, earlier): (Vec<_>, Vec<_>) = rest
            .into_iter()
            .partition(|g| g.kind == TopicKind::Imported);
        if !earlier.is_empty() {
            list = list
                .child(el().h(8.0))
                .child(section("EARLIER", dark))
                .children(earlier.into_iter().map(block));
        }
        if !quiet.is_empty() {
            list = list.child(el().h(8.0)).child(
                fold_row(
                    "quiet-toggle",
                    &format!("QUIET ({})", quiet.len()),
                    s.quiet_open,
                    &t,
                )
                .on_press(|s: &mut State| s.quiet_open = !s.quiet_open),
            );
            if s.quiet_open {
                list = list.children(quiet.into_iter().map(block));
            }
        }
        list = list.children(imported.into_iter().map(block));
        list = list.child(archived_block(s, touch, dark));
        list = list.child(hobby_block(s, touch, dark));
    }

    let footer = row()
        .w_full()
        .gap(2.0)
        .child(
            th::ghost("Import", Some(&icons::IMPORT), "import", &t)
                .on_press(|s: &mut State| s.show_overlay(Overlay::Import)),
        )
        .child(el().grow(1.0));
    // Windows on other machines: the desktop app only (it runs ssh).
    #[cfg(not(target_arch = "wasm32"))]
    let footer = footer.child(
        th::icon_button(
            &icons::SERVER,
            "Open a window on another machine",
            "remote",
            &t,
        )
        .on_press(|s: &mut State| s.show_overlay(Overlay::Remote)),
    );
    let footer = footer.child(
        th::ghost("Settings", Some(&icons::SLIDERS), "settings", &t)
            .on_press(|s: &mut State| s.show_overlay(Overlay::Settings)),
    );

    col()
        .key("left-bar")
        .h_full()
        .min_h(0.0)
        .padding(10.0)
        .gap(6.0)
        .fill(t.app)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.separator)
        .child(header)
        .child(
            row()
                .w_full()
                .center_y()
                .child(new_session)
                .child(el().grow(1.0))
                .child(overview),
        )
        .child(filter)
        .child(
            col()
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .scroll(ScrollSpec::default())
                .key("left-scroll")
                .child(list),
        )
        .child(el().h(1.0).w_full().fill(t.separator))
        .child(footer)
}

/// Matches a search lists of each topic before "Show all", so one topic
/// can't push the others out of reach.
const TOPIC_MATCHES: usize = 8;

/// The topic over its matches.
fn match_heading(g: &view::TopicGroup, dark: bool) -> El {
    let t = th::theme(dark);
    row()
        .key(format!("match-topic-{}", g.kind.key()))
        .w_full()
        .gap(7.0)
        .px(8.0)
        .pt(8.0)
        .pb(2.0)
        .center_y()
        .child(
            text(g.name.clone())
                .font(ty::SMALL)
                .color(t.text_secondary)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            text(g.trees.len().to_string())
                .font(ty::SMALL)
                .color(t.text3),
        )
}

/// A thread outside the trees, with where it sits under its name. `list`
/// names the section, as one thread can be in several.
fn thread_row(s: &State, list: &str, r: &view::ThreadRow, dark: bool) -> El {
    let t = th::theme(dark);
    let id = r.thread_id.clone();
    let focused = s.focused() == Some(r.thread_id.as_str());
    let mark = match s.model.thread(&r.thread_id) {
        Some(th) if th.color.is_some() || th.state != ThreadState::Idle => marker(th, dark, 8.0),
        _ => dot(t.separator, 8.0),
    };
    let item = row()
        .key(format!("{list}-{}", r.thread_id))
        .w_full()
        .gap(9.0)
        .padding(6.0)
        .px(8.0)
        .radius(8.0)
        .center_y()
        .hover_group()
        .cursor(Cursor::Pointer)
        .child(mark)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(r.label.clone())
                        .font(ty::UI)
                        .color(if focused { t.text } else { t.text_secondary })
                        .truncate(),
                )
                .child(
                    text(r.context.clone())
                        .font(ty::SMALL)
                        .color(t.text3)
                        .truncate(),
                ),
        )
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx));
    let item = menu::on_thread(item, &r.thread_id);
    if focused {
        item.fill(t.raised)
    } else {
        item.hover_fill(t.hover)
    }
}

/// Trees "Show all" shows at most: the search finds the rest.
pub(super) const ALL_TREES: usize = 100;

/// Whether a topic's sessions show under it: unless the user folded or
/// opened it, those of hot topics and the loose ones do.
fn topic_open(s: &State, g: &view::TopicGroup) -> bool {
    let chosen = s.topic_folds.get(g.kind.key());
    chosen
        .copied()
        .unwrap_or(g.hot || g.kind == TopicKind::Loose)
}

/// Folds a set's group the other way.
fn flip(set: &mut std::collections::HashSet<String>, key: &str) {
    if !set.remove(key) {
        set.insert(key.to_string());
    }
}

/// "Show all 12" / "Show fewer" under a group with more trees than it lists.
/// `first`: how many it lists before "Show all".
pub(super) fn more_link(s: &State, g: &view::TopicGroup, first: usize, dark: bool) -> Option<El> {
    let all = s.all_topics.contains(g.kind.key());
    if g.shown_first(false, first).count() == g.trees.len() {
        return None;
    }
    let label = if all {
        "Show fewer".to_string()
    } else if g.trees.len() > ALL_TREES {
        format!("Show {ALL_TREES} of {}", g.trees.len())
    } else {
        format!("Show all {}", g.trees.len())
    };
    let key = g.kind.key().to_string();
    Some(
        link(label, format!("more-{key}"), dark)
            .on_press(move |s: &mut State| flip(&mut s.all_topics, &key)),
    )
}

/// A topic's row and, when open, its latest trees (`all`: every one).
fn topic_block(
    s: &State,
    g: &view::TopicGroup,
    open: bool,
    all: bool,
    touch: bool,
    dark: bool,
) -> El {
    let mut block = col()
        .w_full()
        .gap(4.0)
        .child(topic_row(g, open, touch, dark));
    if !open {
        return block;
    }
    for tree in g.shown(all).take(ALL_TREES) {
        block = block.child(tree_row(s, tree, 1, None, touch, dark));
    }
    block.children(more_link(s, g, view::TOPIC_TREES, dark).map(|l| l.px(30.0)))
}

/// `touch`: nothing hovers, so "+" always shows.
fn topic_row(g: &view::TopicGroup, open: bool, touch: bool, dark: bool) -> El {
    let t = th::theme(dark);
    let key = g.kind.key().to_string();
    let mut r = row()
        .key(format!("topic-{key}"))
        .w_full()
        .gap(7.0)
        .padding(6.0)
        .px(8.0)
        .radius(8.0)
        .center_y()
        .hover_group()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(format!("{} ({} sessions)", g.name, g.trees.len()))
        .child(
            icon(
                if open {
                    &icons::CHEVRON_DOWN
                } else {
                    &icons::CHEVRON_RIGHT
                },
                13.0,
            )
            .color(t.text3),
        )
        .child(
            text(g.name.clone())
                .font(ty::UI_STRONG)
                .color(if matches!(g.kind, TopicKind::Topic(_)) {
                    t.text
                } else {
                    t.text_secondary
                })
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if !open && g.any_needs_input {
        r = r.child(el().size(8.0, 8.0).radius(4.0).border(1.5, t.text));
    } else if !open && g.any_running {
        r = r.child(dot(state_color(ThreadState::Running, dark), 8.0).looping(MARKER.spec()));
    }
    if g.todo > 0 && !open {
        r = r.child(pin_badge(true, &t).help(format!("{} pinned", g.todo)));
    }
    if g.unread > 0 && !open {
        r = r.child(unread_badge(g.unread, &t));
    }
    r = r.child(
        text(g.trees.len().to_string())
            .font(ty::SMALL)
            .color(t.text3),
    );
    if let TopicKind::Topic(id) = &g.kind {
        let new = id.clone();
        r = r.child(
            row_action(
                &icons::PLUS,
                &format!("New session in {}", g.name),
                format!("new-in-{id}"),
                touch,
                &t,
            )
            .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                s.begin_new_session(Some(new.clone()), tx)
            }),
        );
        r = menu::on_topic(r, id);
    }
    r.on_press(move |s: &mut State| {
        s.topic_folds.insert(key.clone(), !open);
    })
}

pub(super) fn unread_badge(n: usize, t: &th::Theme) -> El {
    text(n.to_string())
        .font(ty::SMALL)
        .color(t.bg)
        .padding(2.0)
        .radius(6.0)
        .fill(t.text_secondary)
}

/// The heading of a section that folds.
fn fold_row(key: &str, label: &str, open: bool, t: &th::Theme) -> El {
    row()
        .key(key.to_string())
        .w_full()
        .gap(6.0)
        .padding(6.0)
        .px(8.0)
        .radius(8.0)
        .center_y()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(format!("{} {label}", if open { "Hide" } else { "Show" }))
        .child(
            icon(
                if open {
                    &icons::CHEVRON_DOWN
                } else {
                    &icons::CHEVRON_RIGHT
                },
                13.0,
            )
            .color(t.text3),
        )
        .child(text(label.to_string()).font(ty::SECTION).color(t.text3))
}

/// Archived threads, collapsed by default, each with a Restore button.
fn archived_block(s: &State, touch: bool, dark: bool) -> El {
    let t = th::theme(dark);
    let rows = view::archived_rows(&s.model);
    let mut block = col().w_full().gap(2.0);
    if rows.is_empty() {
        return block;
    }
    let open = s.archived_open;
    block = block.child(el().h(8.0)).child(
        fold_row(
            "archived-toggle",
            &format!("ARCHIVED ({})", rows.len()),
            open,
            &t,
        )
        .on_press(|s: &mut State| s.archived_open = !s.archived_open),
    );
    if !open {
        return block;
    }
    for r in rows {
        let id = r.thread_id.clone();
        let restore_id = r.thread_id.clone();
        let focused = s.focused() == Some(r.thread_id.as_str());
        let mut item = row()
            .key(format!("archived-{}", r.thread_id))
            .w_full()
            .gap(6.0)
            .padding(5.0)
            .px(8.0)
            .radius(8.0)
            .center_y()
            .hover_group()
            .cursor(Cursor::Pointer)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        text(r.label.clone())
                            .font(ty::UI)
                            .color(if focused { t.text } else { t.text_secondary })
                            .truncate(),
                    )
                    .child(
                        text(r.context.clone())
                            .font(ty::SMALL)
                            .color(t.text3)
                            .truncate(),
                    ),
            )
            .child(
                row_action(
                    &icons::UNARCHIVE,
                    "Restore",
                    format!("restore-{}", r.thread_id),
                    touch,
                    &t,
                )
                .on_press(move |s: &mut State| s.set_archived(&restore_id, false)),
            )
            .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx));
        item = menu::on_thread(item, &r.thread_id);
        item = if focused {
            item.fill(t.raised)
        } else {
            item.hover_fill(t.hover)
        };
        block = block.child(item);
    }
    block
}

/// A work window's hobby sessions on agents cleared for work, collapsed by
/// default, each with a button that moves it to work (docs/PROFILES.md).
fn hobby_block(s: &State, touch: bool, dark: bool) -> El {
    let t = th::theme(dark);
    let rows = view::hobby_rows(&s.model);
    let mut block = col().w_full().gap(2.0);
    if rows.is_empty() {
        return block;
    }
    let open = s.hobby_open;
    block = block.child(el().h(8.0)).child(
        fold_row("hobby-toggle", &format!("HOBBY ({})", rows.len()), open, &t)
            .on_press(|s: &mut State| s.hobby_open = !s.hobby_open),
    );
    if !open {
        return block;
    }
    for r in rows {
        let move_id = r.thread_id.clone();
        let agent = s
            .model
            .hobby
            .get(&r.thread_id)
            .map(|t| backends::label(&t.backend))
            .unwrap_or_default();
        let item = row()
            .key(format!("hobby-{}", r.thread_id))
            .w_full()
            .gap(6.0)
            .padding(5.0)
            .px(8.0)
            .radius(8.0)
            .center_y()
            .hover_group()
            .hover_fill(t.hover)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        text(r.label.clone())
                            .font(ty::UI)
                            .color(t.text_secondary)
                            .truncate(),
                    )
                    .child(
                        text(format!("{agent} \u{00b7} {}", r.context))
                            .font(ty::SMALL)
                            .color(t.text3)
                            .truncate(),
                    ),
            )
            .child(
                row_action(
                    &icons::IMPORT,
                    "Move to work",
                    format!("to-work-{}", r.thread_id),
                    touch,
                    &t,
                )
                .on_press(move |s: &mut State| s.set_work(&move_id, true)),
            );
        block = block.child(item);
    }
    block
}

/// The pin on a pinned thread's row. `own`: the thread itself is pinned;
/// greyer: a branch below it.
pub(super) fn pin_badge(own: bool, t: &th::Theme) -> El {
    icon(&icons::PIN, 14.0).color(if own { t.accent } else { t.text3 })
}

/// A small button at the end of a row, shown while the row is hovered (or
/// at rest on `touch`).
fn row_action(
    glyph: &'static rune::Icon,
    label: &str,
    key: String,
    touch: bool,
    t: &th::Theme,
) -> El {
    el().key(key)
        .size(22.0, 22.0)
        .radius(6.0)
        .center()
        .hover_fill(t.card_border)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string())
        .help(label.to_string())
        .group_opacity(if touch { 1.0 } else { 0.0 }, 1.0)
        .child(icon(glyph, 14.0).color(t.text_secondary))
}

/// `now`: say how long ago something last happened in it (a search).
fn tree_row(
    s: &State,
    node: &view::TreeNode,
    depth: usize,
    now: Option<i64>,
    touch: bool,
    dark: bool,
) -> El {
    let t = th::theme(dark);
    let th = &node.thread;
    let open = s.expanded.contains(&th.id);
    let focused = s.focused() == Some(th.id.as_str());
    // A collapsed entry summarises its subtree: pulsing if anything runs,
    // a ring if anything needs input (SPEC §6.5).
    let mark = if !open && node.any_needs_input {
        el().size(8.0, 8.0).radius(4.0).border(1.5, t.text)
    } else if !open && node.any_running {
        dot(state_color(ThreadState::Running, dark), 8.0).looping(MARKER.spec())
    } else if th.color.is_some() || th.state != ThreadState::Idle {
        marker(th, dark, 8.0)
    } else {
        dot(t.separator, 8.0)
    };
    let id = th.id.clone();
    let toggle_id = th.id.clone();
    let disclosure = if node.children.is_empty() {
        el().w(14.0)
    } else {
        el().size(16.0, 16.0)
            .center()
            .child(
                icon(
                    if open {
                        &icons::CHEVRON_DOWN
                    } else {
                        &icons::CHEVRON_RIGHT
                    },
                    12.0,
                )
                .color(t.text3),
            )
            .cursor(Cursor::Pointer)
            .role("button")
            .label(if open { "Collapse" } else { "Expand" })
            .key(format!("toggle-{}", th.id))
            .on_press(move |s: &mut State| {
                if !s.expanded.remove(&toggle_id) {
                    s.expanded.insert(toggle_id.clone());
                }
            })
    };
    let archive_id = th.id.clone();
    let mut r = row()
        .key(format!("tree-{}", th.id))
        .w_full()
        .gap(6.0)
        .padding(5.0)
        .px(6.0)
        .radius(8.0)
        .center_y()
        .hover_group()
        .child(el().w(depth as f32 * 12.0))
        .child(disclosure)
        .child(mark)
        .child(
            text(view::label(th, if depth == 0 { 6 } else { 5 }))
                .font(if depth == 0 { ty::UI_STRONG } else { ty::UI })
                .color(if focused { t.text } else { t.text_secondary })
                .truncate()
                .grow(1.0)
                .min_w(0.0)
                .cursor(Cursor::Pointer)
                .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx)),
        );
    if th.todo {
        r = r.child(pin_badge(true, &t).help("Pinned"));
    } else if node.any_todo && !open {
        r = r.child(pin_badge(false, &t).help("A branch below is pinned"));
    }
    // Done & unread itself: its colour's dot, so an open tree shows which
    // branch is new, not only that something below is (SPEC §6.7).
    if th.is_done_unread() && !th.archived {
        r = r.child(dot(thread_color(th, dark), 6.0).help("New"));
    }
    if node.unread_descendants > 0 && !open {
        r = r.child(
            text(node.unread_descendants.to_string())
                .font(ty::SMALL)
                .color(t.bg)
                .padding(2.0)
                .radius(6.0)
                .fill(t.text_secondary),
        );
    }
    if let Some(now) = now {
        r = r.child(
            text(super::overview::age(now - node.latest))
                .font(ty::SMALL)
                .color(t.text3),
        );
    }
    // Archive only on hover: the badge above stays readable at rest. Not in
    // a search, where the age takes its place (the menu has it too).
    if !touch && now.is_none() {
        r = r.child(
            row_action(
                &icons::ARCHIVE,
                if th.is_root() {
                    "Archive this session and its branches"
                } else {
                    "Archive this branch"
                },
                format!("archive-{}", th.id),
                false,
                &t,
            )
            .on_press(move |s: &mut State| s.set_archived(&archive_id, true)),
        );
    }
    if focused {
        r = r.fill(t.raised);
    } else {
        r = r.hover_fill(t.hover);
    }
    let r = menu::on_thread(r, &th.id);
    let mut c = col().w_full().child(r);
    if open {
        for ch in &node.children {
            c = c.child(tree_row(s, ch, depth + 1, now, touch, dark));
        }
    }
    c
}
