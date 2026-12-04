//! The thread menu: a right-click on a thread wherever it shows (left bar
//! row, highlight, checkpoint chip, right bar card) opens it, and so does
//! the arrow beside Up and Bring back, whose menus offer "… and archive".

use rune::{Cx, El, PointerPress, Tx};
use rune_kit::{Menu, MenuItem};

use super::{icons, theme};
use burrow_protocol::ClientMsg;

use crate::{MenuKind, State, ThreadMenu};

/// Menu and item keys, for tests.
pub const KEY: &str = "thread-menu";

/// Opens the thread menu for `thread` on a right-click on `e`.
pub fn on_thread(e: El, thread: &str) -> El {
    let id = thread.to_string();
    e.on_secondary_press(move |s: &mut State, p: PointerPress, _tx: &mut Tx| {
        open(s, &id, (p.x, p.y), MenuKind::Thread)
    })
}

pub fn open(s: &mut State, thread: &str, at: (f32, f32), kind: MenuKind) {
    s.thread_menu = Some(ThreadMenu {
        thread: thread.to_string(),
        at,
        kind,
    });
}

/// The arrow half of a split button: its menu opens under it.
pub fn arrow_key(kind: MenuKind) -> &'static str {
    match kind {
        MenuKind::Up => "up-more",
        MenuKind::BringBack => "bring-back-more",
        MenuKind::Thread | MenuKind::Text => "",
    }
}

const WIDTH: f32 = 210.0;

/// The open menu's surface, pushed onto `layer` (over everything).
pub fn build(s: &State, cx: &mut Cx<State>, dark: bool, layer: &mut Vec<El>) {
    let Some(m) = &s.thread_menu else { return };
    let t = theme::theme(dark);
    let kit = theme::kit(&t);
    // A split button's menu hangs from its arrow, right-aligned with it.
    let (x, y) = match cx.layout(arrow_key(m.kind)) {
        Some([x, y, w, h]) if !arrow_key(m.kind).is_empty() => {
            ((x + w - WIDTH).max(0.0), y + h + 4.0)
        }
        _ => m.at,
    };
    let mut menu = Menu::new(KEY)
        .open(true)
        .at(x, y)
        .min_width(WIDTH)
        .on_close(|s: &mut State| s.thread_menu = None);
    for item in items(s, m) {
        menu = menu.item(item);
    }
    // The trigger is only an anchor for focus; the menu stands alone.
    let _ = menu.build(&kit, layer);
}

fn item(label: &str, key: &str) -> MenuItem {
    MenuItem::new(label).key(format!("menu-{key}"))
}

fn items(s: &State, m: &ThreadMenu) -> Vec<MenuItem> {
    let id = m.thread.clone();
    if m.kind == MenuKind::Text {
        let txt = s.selected_text.clone().unwrap_or_default();
        return vec![item("Copy", "copy").icon(&icons::FILE).on_select_tx(
            move |s: &mut State, tx: &mut Tx| {
                tx.copy(txt.clone());
                s.thread_menu = None;
            },
        )];
    }
    let Some(th) = s.model.thread(&id) else {
        return Vec::new();
    };
    let can_bring_back = th.parent_id.is_some() && !th.state.is_busy();
    let mut v = Vec::new();
    match m.kind {
        MenuKind::Up => {
            v.push(
                item("Up and archive", "up-archive")
                    .icon(&icons::ARCHIVE)
                    .on_select_tx(|s: &mut State, tx: &mut Tx| {
                        s.thread_menu = None;
                        s.up_and_archive(tx);
                    }),
            );
        }
        MenuKind::BringBack => {
            v.push(
                item("Bring back and archive", "bring-back-archive")
                    .icon(&icons::ARCHIVE)
                    .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                        s.thread_menu = None;
                        s.bring_back_and_archive(&id, tx);
                    }),
            );
        }
        MenuKind::Thread => {
            let open_id = id.clone();
            v.push(
                item("Open", "open")
                    .icon(&icons::CHEVRON_RIGHT)
                    .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                        s.thread_menu = None;
                        // From its parent's conversation, as a click on the
                        // highlight would (side by side on a desktop).
                        let from_parent = s
                            .model
                            .thread(&open_id)
                            .and_then(|t| t.parent_id.as_deref())
                            == s.focused();
                        if from_parent {
                            s.open_child(&open_id, tx);
                        } else {
                            s.open(&open_id, tx);
                        }
                    }),
            );
            if can_bring_back && !th.archived {
                let (a, b) = (id.clone(), id.clone());
                v.push(
                    item("Bring back", "bring-back")
                        .icon(&icons::BRING_BACK)
                        .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                            s.thread_menu = None;
                            s.bring_back(&a, tx);
                        }),
                );
                v.push(
                    item("Bring back and archive", "bring-back-archive")
                        .icon(&icons::ARCHIVE)
                        .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                            s.thread_menu = None;
                            s.bring_back_and_archive(&b, tx);
                        }),
                );
            }
            if !th.session_id.is_empty() {
                let name_id = id.clone();
                v.push(
                    item("Regenerate name", "regenerate-name")
                        .icon(&icons::REFRESH)
                        .on_select(move |s: &mut State| {
                            s.thread_menu = None;
                            s.send(ClientMsg::RegenerateTitle {
                                thread: name_id.clone(),
                            });
                        }),
                );
            }
            let todo_id = id.clone();
            let todo = th.todo;
            v.push(
                item(if todo { "Clear to do" } else { "Mark to do" }, "todo")
                    .icon(&icons::PIN)
                    .on_select(move |s: &mut State| {
                        s.thread_menu = None;
                        s.set_todo(&todo_id, !todo);
                    }),
            );
            v.push(if th.archived {
                item("Restore", "restore")
                    .icon(&icons::UNARCHIVE)
                    .on_select(move |s: &mut State| {
                        s.thread_menu = None;
                        s.set_archived(&id, false);
                    })
            } else {
                item(
                    if th.is_root() {
                        "Archive with its branches"
                    } else {
                        "Archive"
                    },
                    "archive",
                )
                .icon(&icons::ARCHIVE)
                .on_select(move |s: &mut State| {
                    s.thread_menu = None;
                    s.set_archived(&id, true);
                })
            });
        }
        MenuKind::Text => {}
    }
    v
}
