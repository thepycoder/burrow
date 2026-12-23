//! The thread menu: a right-click on a thread wherever it shows (left bar
//! row, highlight, checkpoint chip, right bar card) opens it, and so does
//! the arrow beside Up and Mark for parent, whose menus offer "… and archive".

use rune::{Cx, El, PointerPress, Tx};
use rune_kit::{Menu, MenuItem};

use super::{icons, theme};
use burrow_protocol::{ClientMsg, features};

use crate::{MenuKind, State, ThreadMenu, TopicForm, editor};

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
        MenuKind::Mark => "mark-more",
        MenuKind::Editor => "editor-more",
        MenuKind::Thread
        | MenuKind::Text
        | MenuKind::MoveTo
        | MenuKind::ContinueOn
        | MenuKind::Topic
        | MenuKind::TopicButton => "",
    }
}

/// The overview's button that opens `topic`'s menu.
pub fn topic_button_key(topic: &str) -> String {
    format!("topic-more-{topic}")
}

/// Opens `topic`'s menu on a right-click on `e`.
pub fn on_topic(e: El, topic: &str) -> El {
    let id = topic.to_string();
    e.on_secondary_press(move |s: &mut State, p: PointerPress, _tx: &mut Tx| {
        open(s, &id, (p.x, p.y), MenuKind::Topic)
    })
}

const WIDTH: f32 = 210.0;

/// The editor menu's: it lists paths.
const EDITOR_WIDTH: f32 = 340.0;

/// The open menu's surface, pushed onto `layer` (over everything).
pub fn build(s: &State, cx: &mut Cx<State>, dark: bool, layer: &mut Vec<El>) {
    let Some(m) = &s.thread_menu else { return };
    let t = theme::theme(dark);
    let kit = theme::kit(&t);
    // A split button's menu hangs from its arrow, right-aligned with it.
    let width = match m.kind {
        MenuKind::Editor => EDITOR_WIDTH,
        _ => WIDTH,
    };
    let button = match m.kind {
        MenuKind::TopicButton => topic_button_key(&m.thread),
        kind => arrow_key(kind).to_string(),
    };
    let (x, y) = match cx.layout(&button) {
        Some([x, y, w, h]) if !button.is_empty() => ((x + w - width).max(0.0), y + h + 4.0),
        _ => m.at,
    };
    let mut menu = Menu::new(KEY)
        .open(true)
        .at(x, y)
        .min_width(width)
        .on_close(|s: &mut State| s.thread_menu = None);
    if m.kind == MenuKind::Editor {
        menu = editor_items(s, &m.thread, menu);
    } else {
        for item in items(s, m) {
            menu = menu.item(item);
        }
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
    if matches!(m.kind, MenuKind::Topic | MenuKind::TopicButton) {
        return topic_items(s, &id);
    }
    let Some(th) = s.model.thread(&id) else {
        return Vec::new();
    };
    if m.kind == MenuKind::MoveTo {
        return move_items(s, &id);
    }
    if m.kind == MenuKind::ContinueOn {
        return continue_items(s, &id);
    }
    let branch = th.anchor.as_ref().is_some_and(|a| !a.handover);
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
        MenuKind::Mark => {
            v.extend(conclusion_items(th));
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
            if branch {
                let a = id.clone();
                v.push(
                    item(
                        if th.marked {
                            "Unmark for parent"
                        } else {
                            "Mark for parent"
                        },
                        "mark",
                    )
                    .icon(&icons::MARK)
                    .on_select(move |s: &mut State| {
                        s.thread_menu = None;
                        s.toggle_marked(&a);
                    }),
                );
                v.extend(conclusion_items(th));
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
            if !continue_items(s, &id).is_empty() {
                let (cont_id, at) = (id.clone(), m.at);
                v.push(
                    item("Continue on another agent\u{2026}", "continue-on")
                        .icon(&icons::CHEVRON_RIGHT)
                        .on_select(move |s: &mut State| {
                            open(s, &cont_id, at, MenuKind::ContinueOn)
                        }),
                );
            }
            let (move_id, at) = (id.clone(), m.at);
            v.push(
                item("Move to topic\u{2026}", "move")
                    .icon(&icons::TOPIC)
                    .on_select(move |s: &mut State| open(s, &move_id, at, MenuKind::MoveTo)),
            );
            let todo_id = id.clone();
            let todo = th.todo;
            v.push(
                item(if todo { "Unpin" } else { "Pin" }, "todo")
                    .icon(&icons::PIN)
                    .on_select(move |s: &mut State| {
                        s.thread_menu = None;
                        s.set_todo(&todo_id, !todo);
                    }),
            );
            if let Some((label, work)) = side_move(s) {
                let side_id = id.clone();
                v.push(item(label, "move-side").icon(&icons::ARROW_LEFT).on_select(
                    move |s: &mut State| {
                        s.thread_menu = None;
                        s.set_work(&side_id, work);
                    },
                ));
            }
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
        MenuKind::Text
        | MenuKind::Editor
        | MenuKind::MoveTo
        | MenuKind::ContinueOn
        | MenuKind::Topic
        | MenuKind::TopicButton => {}
    }
    v
}

/// The topics `thread`'s tree can be filed under, its own one ticked.
/// The agents `thread` can continue on: those offered here other than its
/// own, and for a work session only those cleared for work. None while a
/// turn runs or before it has a session.
fn continue_items(s: &State, thread: &str) -> Vec<MenuItem> {
    use burrow_protocol::{backends, features};
    let Some(th) = s.model.thread(thread) else {
        return Vec::new();
    };
    if !s.model.has_feature(features::CONTINUE_ON) || th.session_id.is_empty() || th.state.is_busy()
    {
        return Vec::new();
    }
    burrow_client::view::offered_backends(&s.model)
        .into_iter()
        .filter(|b| *b != th.backend)
        .filter(|b| !th.work || s.model.has_feature(&features::cleared(b)))
        .map(|b| {
            let id = thread.to_string();
            item(backends::label(b), &format!("continue-{b}"))
                .on_select(move |s: &mut State| s.continue_on(&id, b))
        })
        .collect()
}

fn move_items(s: &State, thread: &str) -> Vec<MenuItem> {
    let now = burrow_client::view::topic_of(&s.model, thread).map(|t| t.id.as_str());
    let mut topics: Vec<_> = s.model.topics.iter().collect();
    topics.sort_by_key(|t| t.name.to_lowercase());
    let mut v: Vec<MenuItem> = topics
        .into_iter()
        .map(|t| {
            let (id, topic) = (thread.to_string(), t.id.clone());
            item(&t.name, &format!("to-{}", t.id))
                .checked(now == Some(t.id.as_str()))
                .on_select(move |s: &mut State| s.set_topic(&id, Some(topic.clone())))
        })
        .collect();
    if now.is_some() {
        let id = thread.to_string();
        v.push(item("No topic", "to-none").on_select(move |s: &mut State| s.set_topic(&id, None)));
    }
    let id = thread.to_string();
    v.push(
        item("New topic\u{2026}", "to-new")
            .icon(&icons::PLUS)
            .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                s.name_topic(TopicForm::New(Some(id.clone())), tx)
            }),
    );
    v
}

fn topic_items(s: &State, topic: &str) -> Vec<MenuItem> {
    let (new, rename, delete) = (topic.to_string(), topic.to_string(), topic.to_string());
    let mut v = vec![
        item("New session", "topic-new")
            .icon(&icons::PLUS)
            .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                s.thread_menu = None;
                s.begin_new_session(Some(new.clone()), tx);
            }),
        item("Rename", "topic-rename")
            .icon(&icons::PENCIL)
            .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                s.name_topic(TopicForm::Rename(rename.clone()), tx)
            }),
        // Its sessions stay, so it asks nothing.
        item("Remove topic, keep its sessions", "topic-delete")
            .icon(&icons::ARCHIVE)
            .on_select(move |s: &mut State| {
                s.thread_menu = None;
                s.send(ClientMsg::DeleteTopic {
                    topic: delete.clone(),
                });
            }),
    ];
    if let Some((label, work)) = side_move(s) {
        let topic = topic.to_string();
        v.push(
            item(&format!("{label} with its sessions"), "topic-move-side")
                .icon(&icons::ARROW_LEFT)
                .on_select(move |s: &mut State| {
                    s.thread_menu = None;
                    s.send(ClientMsg::SetTopicWork {
                        topic: topic.clone(),
                        work,
                    });
                }),
        );
    }
    v
}

/// "Move to work" in a hobby window, "Move to hobby" in a work one, with
/// the side it moves to; nothing when profiles are off (docs/PROFILES.md).
fn side_move(s: &State) -> Option<(&'static str, bool)> {
    if !s.model.has_feature(features::PROFILES) {
        return None;
    }
    Some(if s.model.has_feature(features::WORK_WINDOW) {
        ("Move to hobby", false)
    } else {
        ("Move to work", true)
    })
}

/// The apps to open the folder `thread`'s agent works in with (picked once,
/// kept for the project), the other folders it has to do with, then the
/// files it changed.
fn editor_items(s: &State, thread: &str, mut menu: Menu) -> Menu {
    let (Some(th), Some(w)) = (s.model.thread(thread), s.workspace(thread)) else {
        return menu;
    };
    menu = menu.group_label(format!("Open {} with", editor::name_of(&w.folder)));
    let current = s.folder_app(thread, &w.folder);
    let editors = s.editors.found.iter().map(|(e, _)| (e.id, e.name));
    for (app, name) in editors.chain([(editor::FILES, "File manager")]) {
        let id = thread.to_string();
        menu = menu.item(
            item(name, &format!("open-with-{app}"))
                .icon(icons::app(app))
                .checked(app == current)
                .on_select(move |s: &mut State| {
                    s.thread_menu = None;
                    s.open_folder_with(&id, app);
                }),
        );
    }
    let mut folders: Vec<(&str, String, &String)> = Vec::new();
    if let Some(main) = &w.main {
        folders.push(("Main project", "main".into(), main));
    }
    for (i, f) in w.others.iter().enumerate() {
        folders.push((editor::name_of(f), format!("other-{i}"), f));
    }
    if th.cwd != w.folder && folders.iter().all(|(_, _, f)| **f != th.cwd) {
        folders.push(("Where it started", "cwd".into(), &th.cwd));
    }
    if !folders.is_empty() {
        menu = menu.separator().group_label("Other folders");
    }
    for (label, key, folder) in folders {
        let (id, path) = (thread.to_string(), folder.clone());
        menu = menu.item(
            item(label, &format!("editor-{key}"))
                // Each in the app picked for it.
                .icon(icons::app(&s.folder_app(thread, folder)))
                .description(short_path(folder, 48))
                .on_select(move |s: &mut State| {
                    s.thread_menu = None;
                    s.open_folder(&id, Some(path.clone()));
                }),
        );
    }
    if !w.files.is_empty() {
        menu = menu.separator().group_label("Changed lately");
    }
    for (i, file) in w.files.iter().enumerate() {
        let (id, path) = (thread.to_string(), file.clone());
        let name = editor::name_of(file);
        let shown = file
            .strip_prefix(&format!("{}/", w.folder))
            .unwrap_or(file)
            .trim_end_matches(name)
            .trim_end_matches('/');
        let mut it = item(name, &format!("editor-file-{i}")).icon(&icons::FILE);
        if !shown.is_empty() {
            it = it.description(short_path(shown, 48));
        }
        menu = menu.item(it.on_select(move |s: &mut State| {
            s.thread_menu = None;
            s.open_path(Some(&id), &path, None);
        }));
    }
    menu
}

/// `path` in at most about `max` characters: its end says most.
fn short_path(path: &str, max: usize) -> String {
    let n = path.chars().count();
    if n <= max {
        return path.to_string();
    }
    let tail: String = path.chars().skip(n - max).collect();
    // From a whole folder name on.
    let tail = tail.find('/').map_or(tail.as_str(), |i| &tail[i..]);
    format!("\u{2026}{tail}")
}

/// A branch's Conclude, and "Mark and archive" (docs/CONCLUSIONS.md).
fn conclusion_items(th: &burrow_protocol::Thread) -> Vec<MenuItem> {
    use burrow_protocol::Concluding;
    let mut v = Vec::new();
    let asked = matches!(
        th.concluding,
        Some(Concluding::Waiting | Concluding::Writing)
    );
    if !asked {
        let a = th.id.clone();
        let label = if th.conclusion.is_some() {
            "Conclude again"
        } else {
            "Conclude"
        };
        v.push(
            item(label, "conclude")
                .icon(&icons::CHECK)
                .on_select(move |s: &mut State| {
                    s.thread_menu = None;
                    s.conclude(&a);
                }),
        );
    }
    if !th.archived {
        let b = th.id.clone();
        v.push(
            item("Mark and archive", "mark-archive")
                .icon(&icons::ARCHIVE)
                .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                    s.thread_menu = None;
                    s.mark_and_archive(&b, tx);
                }),
        );
    }
    v
}
