//! Left bar (SPEC §6.5): Active across all trees, then one entry per tree
//! (collapsed by default), then New session / Import / Settings.

use super::theme::{self as th, ty};
use burrow_client::view::{self, Swatch};
use burrow_protocol::ThreadState;
use rune::{Cursor, El, ScrollSpec, Tx, col, el, icon, row, text, text_input};

use super::{MARKER, dot, icons, link, marker, menu, state_color, thread_color};
use crate::{Overlay, State};

fn section(label: &str, dark: bool) -> El {
    let t = th::theme(dark);
    text(label.to_string())
        .font(ty::SECTION)
        .color(t.text3)
        .padding(6.0)
        .px(8.0)
}

/// The trees of the project or search list are built again only when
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
    let new_session = row()
        .key("new-session")
        .w_full()
        .gap(8.0)
        .padding(8.0)
        .px(10.0)
        .radius(10.0)
        .center_y()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label("New session")
        .child(
            el().size(22.0, 22.0)
                .radius(11.0)
                .center()
                .fill(t.accent)
                .child(icon(&icons::PLUS, 14.0).color(t.on_accent)),
        )
        .child(text("New session").font(ty::UI_STRONG).color(t.text))
        .on_press(|s: &mut State| s.show_overlay(Overlay::NewSession));

    let filter = row()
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
    // To do: pinned above the projects, so a read thread can't get lost.
    let todos = if query.is_empty() {
        view::todo_rows(&s.model)
    } else {
        Vec::new()
    };
    if !todos.is_empty() {
        list = list
            .child(el().h(8.0))
            .child(section(&format!("TO DO ({})", todos.len()), dark));
    }
    for r in todos {
        let id = r.thread_id.clone();
        let clear_id = r.thread_id.clone();
        let focused = s.focused() == Some(r.thread_id.as_str());
        let mark = s
            .model
            .thread(&r.thread_id)
            .map(|th| {
                if th.color.is_some() || th.state != ThreadState::Idle {
                    super::marker(th, dark, 8.0)
                } else {
                    dot(t.separator, 8.0)
                }
            })
            .unwrap_or_else(|| dot(t.separator, 8.0));
        let mut item = row()
            .key(format!("todo-{}", r.thread_id))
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
            .child(
                row_action(
                    &icons::PIN,
                    "Clear to do",
                    format!("untodo-{}", r.thread_id),
                    touch,
                    &t,
                )
                .on_press(move |s: &mut State| s.set_todo(&clear_id, false)),
            )
            .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx));
        item = menu::on_thread(item, &r.thread_id);
        item = if focused {
            item.fill(t.raised)
        } else {
            item.hover_fill(t.hover)
        };
        list = list.child(item);
    }

    if !query.is_empty() {
        let found = view::search_trees(&s.model, &query);
        list = list
            .child(el().h(8.0))
            .child(section(&format!("MATCHES ({})", found.len()), dark));
        if found.is_empty() {
            list = list.child(
                text("No session matches.")
                    .font(ty::UI)
                    .color(t.text_secondary)
                    .padding(4.0),
            );
        }
        let shown = &found[..found.len().min(60)];
        let running = shown.iter().any(|n| n.any_running);
        list = list.child(trees_memo(
            s,
            "matches".into(),
            running,
            (&query, touch),
            dark,
            || {
                let mut matches = col().w_full().gap(4.0);
                for tree in shown {
                    matches = matches.child(tree_row(s, tree, 0, touch, dark)).child(
                        text(view::folder_name(&tree.thread.cwd))
                            .font(ty::SMALL)
                            .color(t.text_secondary)
                            .px(26.0),
                    );
                }
                matches
            },
        ));
    } else {
        list = list.child(el().h(8.0)).child(section("PROJECTS", dark));
        let projects = view::projects(&s.model);
        if projects.is_empty() {
            list = list.child(
                text("No sessions yet.")
                    .font(ty::UI)
                    .color(t.text_secondary)
                    .padding(4.0),
            );
        }
        let focus_cwd = s
            .focused()
            .and_then(|f| s.model.thread(f))
            .map(|t| view::project_key(&t.cwd));
        for p in &projects {
            let open = s.open_projects.contains(&p.cwd)
                || (focus_cwd.as_deref() == Some(p.cwd.as_str())
                    && !s.closed_projects.contains(&p.cwd));
            let all = s.all_projects.contains(&p.cwd);
            let id = format!("project-block-{}", p.cwd);
            list = list.child(trees_memo(
                s,
                id,
                p.any_running,
                (open, all, touch),
                dark,
                || project_block(s, p, open, all, touch, dark),
            ));
        }
        list = list.child(archived_block(s, touch, dark));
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
        .child(new_session)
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

/// Trees shown per open project before "Show all".
const PROJECT_TREES: usize = 8;

/// A project's row and, when open, its most recent trees (`all`: every one).
fn project_block(
    s: &State,
    p: &view::Project,
    open: bool,
    all: bool,
    touch: bool,
    dark: bool,
) -> El {
    let mut block = col()
        .w_full()
        .gap(4.0)
        .child(project_row(p, open, touch, dark));
    if !open {
        return block;
    }
    let cap = if all { usize::MAX } else { PROJECT_TREES };
    for tree in p.trees.iter().take(cap) {
        block = block.child(tree_row(s, tree, 1, touch, dark));
    }
    if p.trees.len() > PROJECT_TREES {
        let cwd = p.cwd.clone();
        let label = if all {
            "Show fewer".to_string()
        } else {
            format!("Show all {}", p.trees.len())
        };
        block = block.child(
            link(label, format!("more-{}", p.cwd), dark)
                .px(30.0)
                .on_press(move |s: &mut State| {
                    if !s.all_projects.remove(&cwd) {
                        s.all_projects.insert(cwd.clone());
                    }
                }),
        );
    }
    block
}

/// `touch`: nothing hovers, so "+" always shows.
fn project_row(p: &view::Project, open: bool, touch: bool, dark: bool) -> El {
    let t = th::theme(dark);
    let cwd = p.cwd.clone();
    let mut r = row()
        .key(format!("project-{}", p.cwd))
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
        .label(format!("{} ({} sessions)", p.cwd, p.trees.len()))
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
        .child(icon(&icons::FOLDER, 15.0).color(if open { t.accent } else { t.text_secondary }))
        .child(
            text(p.name.clone())
                .font(ty::UI_STRONG)
                .color(t.text)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if !open && p.any_needs_input {
        r = r.child(el().size(8.0, 8.0).radius(4.0).border(1.5, t.text));
    } else if !open && p.any_running {
        r = r.child(dot(state_color(ThreadState::Running, dark), 8.0).looping(MARKER.spec()));
    }
    if p.todo > 0 && !open {
        r = r.child(todo_badge(true, &t).help(format!("{} marked to do", p.todo)));
    }
    if p.unread > 0 && !open {
        r = r.child(
            text(p.unread.to_string())
                .font(ty::SMALL)
                .color(t.bg)
                .padding(2.0)
                .radius(6.0)
                .fill(t.text_secondary),
        );
    }
    r = r.child(
        text(p.trees.len().to_string())
            .font(ty::SMALL)
            .color(t.text3),
    );
    // Scratch chats share no folder to start in.
    if p.cwd != view::SCRATCH_GROUP {
        r = r.child(new_in_project(p, touch, &t));
    }
    r.on_press(move |s: &mut State| {
        let focus_cwd = s
            .focused()
            .and_then(|f| s.model.thread(f))
            .map(|t| view::project_key(&t.cwd));
        let open = s.open_projects.contains(&cwd)
            || (focus_cwd.as_deref() == Some(cwd.as_str()) && !s.closed_projects.contains(&cwd));
        if open {
            s.open_projects.remove(&cwd);
            s.closed_projects.insert(cwd.clone());
        } else {
            s.open_projects.insert(cwd.clone());
            s.closed_projects.remove(&cwd);
        }
    })
}

/// "+": a new session in the project's folder, skipping the folder picker.
/// Shown while the row is hovered (or focused), so the list stays calm.
fn new_in_project(p: &view::Project, touch: bool, t: &th::Theme) -> El {
    let cwd = p.cwd.clone();
    let label = format!("New session in {}", p.name);
    el().key(format!("new-in-{}", p.cwd))
        .size(22.0, 22.0)
        .radius(6.0)
        .center()
        .hover_fill(t.card_border)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.clone())
        .help(label)
        .group_opacity(if touch { 1.0 } else { 0.0 }, 1.0)
        .child(icon(&icons::PLUS, 14.0).color(t.text_secondary))
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.begin_new_root(cwd.clone(), tx))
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
        row()
            .key("archived-toggle")
            .w_full()
            .gap(6.0)
            .padding(6.0)
            .px(8.0)
            .radius(8.0)
            .center_y()
            .hover_fill(t.hover)
            .cursor(Cursor::Pointer)
            .role("button")
            .label(if open {
                "Hide archived"
            } else {
                "Show archived"
            })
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
                text(format!("ARCHIVED ({})", rows.len()))
                    .font(ty::SECTION)
                    .color(t.text3),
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

/// The "TODO" pill on a marked thread's row.
/// `filled`: the thread itself; outlined: a branch below it.
fn todo_badge(filled: bool, t: &th::Theme) -> El {
    let b = text("TODO")
        .font(ty::SMALL)
        .padding(1.0)
        .px(5.0)
        .radius(6.0);
    if filled {
        b.color(t.on_accent).fill(t.accent)
    } else {
        b.color(t.accent).border(1.0, t.accent)
    }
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

fn tree_row(s: &State, node: &view::TreeNode, depth: usize, touch: bool, dark: bool) -> El {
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
        r = r.child(todo_badge(true, &t).help("Marked to do"));
    } else if node.any_todo && !open {
        // Collapsed: a branch below is marked; a ring says it's not this one.
        r = r.child(todo_badge(false, &t).help("A branch below is marked to do"));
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
    // Archive only on hover: the badge above stays readable at rest.
    if !touch {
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
            c = c.child(tree_row(s, ch, depth + 1, touch, dark));
        }
    }
    c
}
