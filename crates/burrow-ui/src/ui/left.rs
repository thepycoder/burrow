//! Left bar (SPEC §6.5): Active across all trees, then one entry per tree
//! (collapsed by default), then New session / Import / Settings.

use burrow_client::view::{self, Swatch};
use burrow_protocol::ThreadState;
use rune::tok::{self, type_};
use rune::{Cursor, El, ScrollSpec, Tx, col, el, row, text, text_input};

use super::{dot, link, marker, state_color};
use crate::{Overlay, State};

fn section(label: &str, dark: bool) -> El {
    let t = tok::theme(dark);
    text(label.to_string())
        .font(type_::SECTION)
        .color(t.text_secondary)
        .padding(4.0)
}

pub fn bar(s: &State, dark: bool) -> El {
    let t = tok::theme(dark);
    let mut list = col().w_full().gap(4.0);

    let filter = text_input(&s.tree_filter, type_::BODY)
        .key("tree-filter")
        .label("Filter sessions")
        .placeholder("Filter sessions", t.text_secondary)
        .w_full()
        .padding(6.0)
        .radius(6.0)
        .border(1.0, t.card_border)
        .on_edit(|s: &mut State| &mut s.tree_filter)
        .on_escape(|s: &mut State, _tx: &mut Tx| s.tree_filter.clear());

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
            sw = sw.looping(rune::LoopSpec::opacity(1.6, 0.0, 0.25, 1.0));
        } else if r.state == ThreadState::NeedsInput {
            sw = el().size(8.0, 8.0).radius(4.0).border(1.5, t.text);
        }
        let id = r.thread_id.clone();
        list = list.child(
            row()
                .key(format!("active-{}", r.thread_id))
                .w_full()
                .gap(8.0)
                .padding(4.0)
                .radius(6.0)
                .center_y()
                .hover_fill(t.hover)
                .cursor(Cursor::Pointer)
                .child(sw)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .child(
                            text(r.label.clone())
                                .font(type_::LABEL)
                                .color(t.text)
                                .truncate(),
                        )
                        .child(
                            text(r.tree_title.clone())
                                .font(type_::MONO_CAPTION)
                                .color(t.text_secondary)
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
    if !query.is_empty() {
        let found = view::search_trees(&s.model, &query);
        list = list
            .child(el().h(8.0))
            .child(section(&format!("MATCHES ({})", found.len()), dark));
        if found.is_empty() {
            list = list.child(
                text("No session matches.")
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .padding(4.0),
            );
        }
        for tree in found.iter().take(60) {
            list = list.child(tree_row(s, tree, 0, dark)).child(
                text(view::folder_name(&tree.thread.cwd))
                    .font(type_::MONO_CAPTION)
                    .color(t.text_secondary)
                    .px(26.0),
            );
        }
    } else {
        list = list.child(el().h(8.0)).child(section("PROJECTS", dark));
        let projects = view::projects(&s.model);
        if projects.is_empty() {
            list = list.child(
                text("No sessions yet.")
                    .font(type_::LABEL)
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
            list = list.child(project_row(p, open, dark));
            if !open {
                continue;
            }
            let all = s.all_projects.contains(&p.cwd);
            let cap = if all { usize::MAX } else { PROJECT_TREES };
            for tree in p.trees.iter().take(cap) {
                list = list.child(tree_row(s, tree, 1, dark));
            }
            if p.trees.len() > PROJECT_TREES {
                let cwd = p.cwd.clone();
                let label = if all {
                    "Show fewer".to_string()
                } else {
                    format!("Show all {}", p.trees.len())
                };
                list = list.child(
                    link(label, format!("more-{}", p.cwd), dark)
                        .px(30.0)
                        .on_press(move |s: &mut State| {
                            if !s.all_projects.remove(&cwd) {
                                s.all_projects.insert(cwd.clone());
                            }
                        }),
                );
            }
        }
    }

    let footer = col()
        .w_full()
        .gap(2.0)
        .child(
            link("+ New session", "new-session", dark)
                .on_press(|s: &mut State| s.show_overlay(Overlay::NewSession)),
        )
        .child(
            link("Import a Claude Code session", "import", dark)
                .on_press(|s: &mut State| s.show_overlay(Overlay::Import)),
        )
        .child(
            row()
                .gap(4.0)
                .child(
                    link("Settings", "settings", dark)
                        .on_press(|s: &mut State| s.show_overlay(Overlay::Settings)),
                )
                .child(el().grow(1.0))
                .child(
                    link("\u{00ab}", "hide-left", dark)
                        .label("Hide sidebar")
                        .on_press(|s: &mut State| {
                            s.left_open = false;
                            s.drawer = false;
                        }),
                ),
        );

    col()
        .key("left-bar")
        .h_full()
        .min_h(0.0)
        .padding(10.0)
        .gap(6.0)
        .fill(t.card)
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
        .child(footer)
}

/// Trees shown per open project before "Show all".
const PROJECT_TREES: usize = 8;

fn project_row(p: &view::Project, open: bool, dark: bool) -> El {
    let t = tok::theme(dark);
    let cwd = p.cwd.clone();
    let mut r = row()
        .key(format!("project-{}", p.cwd))
        .w_full()
        .gap(6.0)
        .padding(3.0)
        .radius(6.0)
        .center_y()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(format!("{} ({} sessions)", p.cwd, p.trees.len()))
        .child(
            text(if open { "\u{25be}" } else { "\u{25b8}" })
                .font(type_::LABEL)
                .color(t.text_secondary)
                .w(14.0),
        )
        .child(
            text(p.name.clone())
                .font(type_::TITLE)
                .color(t.text)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if !open && p.any_needs_input {
        r = r.child(el().size(8.0, 8.0).radius(4.0).border(1.5, t.text));
    } else if !open && p.any_running {
        r = r.child(
            dot(state_color(ThreadState::Running, dark), 8.0)
                .looping(rune::LoopSpec::opacity(1.6, 0.0, 0.25, 1.0)),
        );
    }
    if p.unread > 0 && !open {
        r = r.child(
            text(p.unread.to_string())
                .font(type_::MONO_CAPTION)
                .color(t.bg)
                .padding(2.0)
                .radius(6.0)
                .fill(t.text_secondary),
        );
    }
    r.child(
        text(p.trees.len().to_string())
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary),
    )
    .on_press(move |s: &mut State| {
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

fn tree_row(s: &State, node: &view::TreeNode, depth: usize, dark: bool) -> El {
    let t = tok::theme(dark);
    let th = &node.thread;
    let open = s.expanded.contains(&th.id);
    let focused = s.focused() == Some(th.id.as_str());
    // A collapsed entry summarises its subtree: pulsing if anything runs,
    // a ring if anything needs input (SPEC §6.5).
    let mark = if !open && node.any_needs_input {
        el().size(8.0, 8.0).radius(4.0).border(1.5, t.text)
    } else if !open && node.any_running {
        dot(state_color(ThreadState::Running, dark), 8.0)
            .looping(rune::LoopSpec::opacity(1.6, 0.0, 0.25, 1.0))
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
        text(if open { "\u{25be}" } else { "\u{25b8}" })
            .font(type_::LABEL)
            .color(t.text_secondary)
            .w(14.0)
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
    let mut r = row()
        .key(format!("tree-{}", th.id))
        .w_full()
        .gap(6.0)
        .padding(3.0)
        .radius(6.0)
        .center_y()
        .child(el().w(depth as f32 * 12.0))
        .child(disclosure)
        .child(mark)
        .child(
            text(view::label(th, if depth == 0 { 6 } else { 5 }))
                .font(if depth == 0 {
                    type_::TITLE
                } else {
                    type_::LABEL
                })
                .color(t.text)
                .truncate()
                .grow(1.0)
                .min_w(0.0)
                .cursor(Cursor::Pointer)
                .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx)),
        );
    if node.unread_descendants > 0 && !open {
        r = r.child(
            text(node.unread_descendants.to_string())
                .font(type_::MONO_CAPTION)
                .color(t.bg)
                .padding(2.0)
                .radius(6.0)
                .fill(t.text_secondary),
        );
    }
    if focused {
        r = r.fill(t.hover);
    } else {
        r = r.hover_fill(t.hover);
    }
    let mut c = col().w_full().child(r);
    if open {
        for ch in &node.children {
            c = c.child(tree_row(s, ch, depth + 1, dark));
        }
    }
    c
}
