//! Things drawn over the layout: the floating Branch / Comment toolbar
//! at a selection (SPEC §6.2), and the modal pages — New session (§6.5),
//! Import (§6.5) and Settings (§7).

use super::theme::{self as th, ty};
use burrow_client::view;
use burrow_protocol::{ClientMsg, ImportableProject, backends, features, settings};
use rune::{Color, Cursor, Cx, El, ScrollSpec, Tx, col, el, row, text, text_input};

use super::{button, choice, effort_row, icons, link, model_rows};
use crate::{AfterAck, Overlay, State, TopicForm};

pub fn branch_toolbar(s: &State, cx: &mut Cx<State>, dark: bool) -> Option<El> {
    if s.selection.is_none() && s.selected_text.is_none() {
        return None;
    }
    let t = th::theme(dark);
    let rects = cx.selection_rects();
    let last = rects.last()?;
    let win = cx.layout("root").unwrap_or([0.0, 0.0, 1280.0, 800.0]);
    let w = cx
        .layout_size("branch-toolbar")
        .map(|s| s[0])
        .unwrap_or(180.0);
    let x = (last[0] + last[2] / 2.0 - w / 2.0).clamp(4.0, (win[2] - w - 4.0).max(4.0));
    let below = last[1] + last[3] + 6.0;
    let y = if below + 48.0 > win[3] {
        (rects.first().map(|r| r[1]).unwrap_or(last[1]) - 48.0).max(4.0)
    } else {
        below
    };
    let mut bar = row()
        .key("branch-toolbar")
        .gap(6.0)
        .absolute(x, y)
        .keeps_text_selection()
        .padding(4.0)
        .radius(12.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(6.0, 18.0, t.shadow);
    // Branching needs a passage it can anchor to; a comment takes any text.
    // Each has a narrow mic part: the same action, then dictation.
    let voice = s.can_dictate();
    if s.selection.is_some() {
        let main = th::primary("Branch", Some(&icons::BRANCH), "branch-btn", &t)
            .corners(if voice {
                [8.0, 0.0, 0.0, 8.0]
            } else {
                [8.0; 4]
            })
            .on_press_tx(|s: &mut State, tx: &mut Tx| s.start_branch(tx));
        bar = bar.child(if voice {
            let mic = voice_part("branch-voice", "Branch by voice", t.on_accent, 8.0)
                .fill(t.accent)
                .hover_fill(t.accent_hover)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.branch_by_voice(tx));
            split(
                main,
                mic,
                Color {
                    a: 0.35,
                    ..t.on_accent
                },
            )
        } else {
            main
        });
    }
    if s.selected_text.is_some() {
        let main = th::ghost("Comment", Some(&icons::COMMENT), "comment-btn", &t)
            .on_press_tx(|s: &mut State, tx: &mut Tx| s.comment(tx));
        bar = bar.child(if voice {
            let mic = voice_part("comment-voice", "Comment by voice", t.text_secondary, 7.0)
                .hover_fill(t.hover)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.comment_by_voice(tx));
            split(main.corners([7.0, 0.0, 0.0, 7.0]), mic, t.card_border)
        } else {
            main
        });
    }
    Some(bar)
}

/// A toolbar button and its mic part, joined by a hairline into one.
fn split(main: El, side: El, line: Color) -> El {
    row()
        .items_stretch()
        .child(main)
        .child(el().w(1.0).fill(line))
        .child(side)
}

/// The mic end of a split button, rounded on the right only.
fn voice_part(key: &'static str, label: &str, ink: Color, r: f32) -> El {
    let shortcut = crate::dictation::SHORTCUT.label();
    el().key(key)
        .w(26.0)
        .center()
        .corners([0.0, r, r, 0.0])
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string())
        .help(format!(
            "{label}: then talk; the mic or {shortcut} to stop, Enter to send"
        ))
        .child(rune::icon(&icons::MIC, 14.0).color(ink))
}

pub fn modal(s: &State, o: Overlay, dark: bool) -> El {
    let t = th::theme(dark);
    let (title, body) = match o {
        Overlay::NewSession => ("New session", new_session(s, dark)),
        Overlay::Import => ("Import a Claude Code session", import(s, dark)),
        Overlay::Settings => ("Settings", settings_page(s, dark)),
        Overlay::Remote => ("Open a window on another machine", remote_hosts(s, dark)),
        Overlay::Topic => (
            match s.topic_form {
                TopicForm::New(_) => "New topic",
                TopicForm::Rename(_) => "Rename topic",
            },
            topic_name(s, dark),
        ),
    };
    // Fits the window both ways: 640 wide at most (Settings, with its name
    // column, 860; narrower on a phone), and shrinking with a short window,
    // where a long page scrolls inside it.
    let (max_w, max_h) = match o {
        Overlay::Settings => (SETTINGS_W, 760.0),
        _ => (640.0, 680.0),
    };
    let card = col()
        .key("modal")
        .w_full()
        .max_w(max_w)
        .max_h(max_h)
        .min_h(0.0)
        .shrink()
        .gap(14.0)
        .padding(22.0)
        .radius(16.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(18.0, 48.0, t.shadow)
        .child(
            row()
                .w_full()
                .center_y()
                .child(text(title).font(ty::TITLE).color(t.text).grow(1.0))
                .child(
                    link("\u{2715}", "modal-close", dark)
                        .label("Close")
                        .on_press(|s: &mut State| s.overlay = None),
                ),
        )
        .child(body);
    col()
        .key("overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .padding(16.0)
        .child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(Color {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.5,
                })
                .on_press(|s: &mut State| s.overlay = None),
        )
        .child(card)
}

fn topic_name(s: &State, dark: bool) -> El {
    let t = th::theme(dark);
    let save = match s.topic_form {
        TopicForm::New(_) => "Create",
        TopicForm::Rename(_) => "Rename",
    };
    row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text_input(&s.topic_edit, ty::INPUT)
                .key("topic-name")
                .label("Topic name")
                .placeholder("What is it about?", t.text3)
                .grow(1.0)
                .min_w(0.0)
                .padding(8.0)
                .px(10.0)
                .radius(10.0)
                .fill(t.raised)
                .on_edit(|s: &mut State| &mut s.topic_edit)
                .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_topic())
                .on_escape(|s: &mut State, _tx: &mut Tx| s.overlay = None),
        )
        .child(th::primary(save, None, "topic-save", &t).on_press(|s: &mut State| s.submit_topic()))
}

fn projects(s: &State) -> Vec<ImportableProject> {
    let mut v = s.model.importable.clone().unwrap_or_default();
    v.sort_by_key(|p| std::cmp::Reverse(p.updated_at));
    v
}

/// Unix milliseconds.
pub(super) fn now_ms() -> i64 {
    rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn ago(ms: i64) -> String {
    let mins = (now_ms() - ms).max(0) / 60_000;
    match mins {
        0 => "just now".into(),
        m if m < 60 => format!("{m} min ago"),
        m if m < 48 * 60 => format!("{} h ago", m / 60),
        m => format!("{} d ago", m / (24 * 60)),
    }
}

/// A directory as its name, with the full path under it.
fn dir_label(cwd: &str, dark: bool) -> El {
    let t = th::theme(dark);
    let name = cwd
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(cwd);
    col()
        .grow(1.0)
        .min_w(0.0)
        .child(
            text(name.to_string())
                .font(ty::TITLE)
                .color(t.text)
                .truncate(),
        )
        .child(
            text(cwd.to_string())
                .font(ty::SMALL)
                .color(t.text_secondary)
                .truncate(),
        )
}

fn new_session(s: &State, dark: bool) -> El {
    let t = th::theme(dark);
    let mut c = col().w_full().gap(10.0).min_h(0.0).child(
        text("Pick a working directory. The agent runs there with your settings, instructions, skills and MCP servers.")
            .font(ty::UI)
            .color(t.text_secondary)
            .wrap(),
    );
    c = c.child(
        row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(
                text_input(&s.path_edit, ty::INPUT)
                    .key("path-input")
                    .label("Working directory")
                    .placeholder("/path/to/project", t.text3)
                    .grow(1.0)
                    .min_w(0.0)
                    .padding(8.0)
                    .px(10.0)
                    .radius(10.0)
                    .fill(t.raised)
                    .on_edit(|s: &mut State| &mut s.path_edit)
                    .on_submit(|s: &mut State, tx: &mut Tx| {
                        let p = s.path_edit.text.clone();
                        s.pick_folder(p, tx)
                    }),
            )
            .child(th::primary("Start here", None, "path-go", &t).on_press_tx(
                |s: &mut State, tx: &mut Tx| {
                    let p = s.path_edit.text.clone();
                    s.pick_folder(p, tx)
                },
            )),
    );
    c = c.child(
        text("RECENT DIRECTORIES")
            .font(ty::SECTION)
            .color(t.text_secondary),
    );
    let mut list = col().w_full().gap(2.0);
    match &s.model.importable {
        None => list = list.child(text("Loading\u{2026}").color(t.text_secondary)),
        Some(_) => {
            for p in projects(s).into_iter().take(30) {
                let cwd = p.cwd.clone();
                list = list.child(
                    row()
                        .key(format!("dir-{}", p.cwd))
                        .w_full()
                        .gap(8.0)
                        .padding(6.0)
                        .radius(6.0)
                        .hover_fill(t.hover)
                        .cursor(Cursor::Pointer)
                        .child(dir_label(&p.cwd, dark))
                        .child(
                            text(ago(p.updated_at))
                                .font(ty::SMALL)
                                .color(t.text_secondary),
                        )
                        .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                            s.pick_folder(cwd.clone(), tx)
                        }),
                );
            }
        }
    }
    c.child(
        col()
            .w_full()
            .min_h(0.0)
            .max_h(380.0)
            .scroll(ScrollSpec::default())
            .key("dir-scroll")
            .child(list),
    )
}

/// Hosts to open a window on (`crate::hosts`): one typed, or one from
/// `~/.ssh/config` and earlier connections.
fn remote_hosts(s: &State, dark: bool) -> El {
    let t = th::theme(dark);
    let connect = |s: &mut State| {
        let h = s.host_edit.text.clone();
        #[cfg(not(target_arch = "wasm32"))]
        s.connect_host(Some(h));
        #[cfg(target_arch = "wasm32")]
        let _ = h;
    };
    let mut c = col()
        .w_full()
        .gap(10.0)
        .min_h(0.0)
        .child(
            text(
                "A new window on another machine, over SSH. Burrow installs and starts its daemon there by itself; your agents run on that machine, with its files and sign-ins.",
            )
            .font(ty::UI)
            .color(t.text_secondary)
            .wrap(),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text_input(&s.host_edit, ty::INPUT)
                        .key("host-input")
                        .label("SSH host")
                        .placeholder("host, user@host or an ~/.ssh/config name", t.text3)
                        .grow(1.0)
                        .min_w(0.0)
                        .padding(8.0)
                        .px(10.0)
                        .radius(10.0)
                        .fill(t.raised)
                        .on_edit(|s: &mut State| &mut s.host_edit)
                        .on_submit(move |s: &mut State, _tx: &mut Tx| connect(s)),
                )
                .child(th::primary("Connect", None, "host-go", &t).on_press(connect)),
        );
    let mut list = col().w_full().gap(2.0);
    let entry = |key: String, name: String, note: &str, host: Option<String>| {
        row()
            .key(key)
            .w_full()
            .gap(8.0)
            .padding(6.0)
            .radius(6.0)
            .center_y()
            .hover_fill(t.hover)
            .cursor(Cursor::Pointer)
            .role("button")
            .label(name.clone())
            .child(icon_slot(dark))
            .child(
                text(name)
                    .font(ty::UI_STRONG)
                    .color(t.text)
                    .grow(1.0)
                    .truncate(),
            )
            .child(
                text(note.to_string())
                    .font(ty::SMALL)
                    .color(t.text_secondary),
            )
            .on_press(move |_s: &mut State| {
                #[cfg(not(target_arch = "wasm32"))]
                _s.connect_host(host.clone());
                #[cfg(target_arch = "wasm32")]
                let _ = &host;
            })
    };
    if s.is_remote() {
        list = list.child(entry(
            "host-local".into(),
            "This computer".into(),
            "local",
            None,
        ));
    }
    for h in &s.host_list {
        let here = s.remote.as_ref().is_some_and(|r| &r.host == h);
        list = list.child(entry(
            format!("host-{h}"),
            h.clone(),
            if here { "this window" } else { "" },
            Some(h.clone()),
        ));
    }
    if s.host_list.is_empty() {
        list = list.child(
            text("No hosts in ~/.ssh/config yet: type one above.")
                .font(ty::UI)
                .color(t.text_secondary),
        );
    }
    c = c.child(text("SSH HOSTS").font(ty::SECTION).color(t.text_secondary));
    c.child(
        col()
            .w_full()
            .min_h(0.0)
            .max_h(380.0)
            .scroll(ScrollSpec::default())
            .key("host-scroll")
            .child(list),
    )
}

fn icon_slot(dark: bool) -> El {
    let t = th::theme(dark);
    rune::icon(&icons::SERVER, 16.0).color(t.text_secondary)
}

fn import(s: &State, dark: bool) -> El {
    let t = th::theme(dark);
    let mut list = col().w_full().gap(2.0);
    match &s.model.importable {
        None => list = list.child(text("Loading\u{2026}").color(t.text_secondary)),
        Some(v) if v.is_empty() => {
            list = list.child(text("No Claude Code sessions found.").color(t.text_secondary))
        }
        Some(_) => {
            for p in projects(s) {
                let open = s.import_open.as_deref() == Some(p.cwd.as_str());
                let cwd = p.cwd.clone();
                list = list.child(
                    row()
                        .key(format!("proj-{}", p.cwd))
                        .w_full()
                        .gap(8.0)
                        .padding(6.0)
                        .radius(6.0)
                        .hover_fill(t.hover)
                        .cursor(Cursor::Pointer)
                        .child(
                            text(if open { "\u{25be}" } else { "\u{25b8}" })
                                .color(t.text_secondary)
                                .w(12.0),
                        )
                        .child(dir_label(&p.cwd, dark))
                        .child(
                            text(format!(
                                "{} \u{00b7} {}",
                                p.sessions.len(),
                                ago(p.updated_at)
                            ))
                            .font(ty::SMALL)
                            .color(t.text_secondary),
                        )
                        .on_press(move |s: &mut State| {
                            s.import_open = if s.import_open.as_deref() == Some(cwd.as_str()) {
                                None
                            } else {
                                Some(cwd.clone())
                            };
                        }),
                );
                if !open {
                    continue;
                }
                let mut sessions = p.sessions.clone();
                sessions.sort_by_key(|x| std::cmp::Reverse(x.updated_at));
                for ses in sessions {
                    let action = match ses.thread_id.clone() {
                        Some(id) => link("Open", format!("open-{}", ses.session_id), dark)
                            .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                                s.overlay = None;
                                s.open(&id, tx);
                            }),
                        None => {
                            let (backend, sid) = (ses.backend.clone(), ses.session_id.clone());
                            button("Import", format!("import-{}", ses.session_id), dark).on_press(
                                move |s: &mut State| {
                                    let r = s.send(ClientMsg::Import {
                                        backend: backend.clone(),
                                        session_id: sid.clone(),
                                    });
                                    s.pending_nav.push((r, AfterAck::Imported));
                                    s.overlay = None;
                                },
                            )
                        }
                    };
                    list = list.child(
                        row()
                            .key(format!("ses-{}", ses.session_id))
                            .w_full()
                            .gap(8.0)
                            .padding(4.0)
                            .center_y()
                            .child(el().w(20.0))
                            .child(
                                col()
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .child(
                                        text(if ses.title.is_empty() {
                                            "(untitled)".to_string()
                                        } else {
                                            ses.title.clone()
                                        })
                                        .font(ty::UI)
                                        .color(t.text)
                                        .truncate(),
                                    )
                                    .child(
                                        text(format!(
                                            "{} messages \u{00b7} {}",
                                            ses.message_count,
                                            ago(ses.updated_at)
                                        ))
                                        .font(ty::SMALL)
                                        .color(t.text_secondary),
                                    ),
                            )
                            .child(action),
                    );
                }
            }
        }
    }
    col()
        .w_full()
        .gap(10.0)
        .min_h(0.0)
        .child(
            text("Opening a session makes it a tree in Burrow. The original is never modified: branching from it forks a new session.")
                .font(ty::UI)
                .color(t.text_secondary)
                .wrap(),
        )
        .child(
            col().w_full()
                .min_h(0.0)
                .max_h(460.0)
                .scroll(ScrollSpec::default())
                .key("import-scroll")
                .child(list),
        )
}

/// Widest the Settings card gets.
const SETTINGS_W: f32 = 860.0;

/// Width of the Settings page's name column. Fixed, so a setting's choices
/// wrap beside it instead of squeezing its name.
const LABEL_W: f32 = 270.0;

/// A heading over a group of settings.
fn settings_section(title: &str, dark: bool) -> El {
    let t = th::theme(dark);
    text(title.to_uppercase())
        .font(ty::SECTION)
        .color(t.text3)
        .key(format!(
            "settings-section-{}",
            title.to_lowercase().replace(' ', "-")
        ))
        .pt(18.0)
        .pb(2.0)
        .px(4.0)
}

/// A setting with one row of choices, chosen at once.
fn setting_row(
    label: &str,
    note: &str,
    options: &[(&str, &str)],
    key: &'static str,
    current: &str,
    dark: bool,
    narrow: bool,
) -> El {
    let mut opts = row().gap(6.0).flex_wrap();
    for (value, name) in options {
        let v = value.to_string();
        opts = opts.child(
            choice(name, format!("set-{key}-{value}"), current == *value, dark)
                .on_press(move |s: &mut State| set_setting(s, key, &v)),
        );
    }
    setting(label, note, vec![opts], dark, narrow)
}

/// A setting: its name and note in the name column, its rows of choices
/// beside them. On a phone the choices go under the name instead.
fn setting(label: &str, note: &str, rows: Vec<El>, dark: bool, narrow: bool) -> El {
    let info = setting_info(label, note, dark);
    if narrow {
        return col()
            .w_full()
            .gap(8.0)
            .padding(4.0)
            .child(info)
            .children(rows);
    }
    row()
        .w_full()
        .gap(20.0)
        .padding(4.0)
        .items_start()
        // Down to the text of the choices beside it.
        .child(info.w(LABEL_W).pt(6.0))
        .child(col().grow(1.0).min_w(0.0).gap(8.0).children(rows))
}

fn setting_info(label: &str, note: &str, dark: bool) -> El {
    let t = th::theme(dark);
    let mut info = col()
        .gap(2.0)
        .min_w(0.0)
        .child(text(label.to_string()).font(ty::UI).color(t.text).wrap());
    if !note.is_empty() {
        info = info.child(
            text(note.to_string())
                .font(ty::SMALL)
                .color(t.text_secondary)
                .wrap(),
        );
    }
    info
}

fn set_setting(s: &mut State, key: &str, value: &str) {
    s.send(ClientMsg::SetSetting {
        key: key.to_string(),
        value: value.to_string(),
    });
    // Optimistic: the daemon echoes Settings right after.
    if let Some(e) = s.model.settings.iter_mut().find(|(k, _)| k == key) {
        e.1 = value.to_string();
    } else {
        s.model.settings.push((key.to_string(), value.to_string()));
    }
}

fn settings_page(s: &State, dark: bool) -> El {
    let t = th::theme(dark);
    let m = &s.model;
    let narrow = s.narrow.get();
    let on_off = [("true", "On"), ("false", "Off")];
    let model = m.setting(settings::DEFAULT_MODEL);
    let effort = m.setting(settings::DEFAULT_EFFORT);
    // A model or effort choice stores its setting ("" = the agent's
    // default); a model id may be one the agent listed at run time.
    let pick_model = |key: &'static str| {
        move |value: Option<String>| {
            move |s: &mut State| set_setting(s, key, value.as_deref().unwrap_or(""))
        }
    };
    let copilot = m.has_feature(features::COPILOT);
    let codex = m.has_feature(features::CODEX);
    let antigravity = m.has_feature(features::ANTIGRAVITY);
    let opencode = m.has_feature(features::OPENCODE);
    let other_agents = copilot || codex || antigravity || opencode;
    // "A", "A and B", "A, B and C".
    let listed = |names: Vec<&str>| match names.as_slice() {
        [] => String::new(),
        [one] => one.to_string(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    };
    let row = |label: &str, note: &str, options: &[(&str, &str)], key: &'static str| {
        setting_row(label, note, options, key, m.setting(key), dark, narrow)
    };

    let appearance = vec![
        settings_section("Appearance", dark),
        row(
            "Theme",
            "",
            &[("dark", "Dark"), ("light", "Light"), ("system", "System")],
            settings::THEME,
        ),
        row(
            "Font",
            "Noto Sans is Google's; Inter is built in (used where Noto Sans isn't installed).",
            &[("noto", "Noto Sans"), ("inter", "Inter")],
            settings::UI_FONT,
        ),
        row(
            "Reply font",
            "Claude's replies in the interface font, or in a serif.",
            &[("sans", "Sans"), ("serif", "Serif")],
            settings::REPLY_FONT,
        ),
    ];

    let conversations = vec![
        settings_section("Conversations", dark),
        row(
            "Return to parent after sending",
            "After a branch's first message, jump back to the highlight and keep reading.",
            &on_off,
            settings::RETURN_TO_PARENT,
        ),
        row(
            "Open branches",
            "Split shows the parent to the left of the branch.",
            &[("split", "Split"), ("full", "Full")],
            settings::CHILD_LAYOUT,
        ),
        row(
            "Sound",
            "A subtle chime when a branch you aren't looking at finishes or needs input.",
            &on_off,
            settings::SOUND,
        ),
        row(
            "Dictation language",
            "What you speak to the microphone button. Detect works for most; naming it helps short clips.",
            &[
                ("", "Detect"),
                ("en", "English"),
                ("nl", "Dutch"),
                ("fr", "French"),
                ("de", "German"),
                ("es", "Spanish"),
            ],
            settings::DICTATION_LANGUAGE,
        ),
    ];

    let mut new_sessions = vec![settings_section("New sessions", dark)];
    if other_agents {
        let agents: Vec<(&str, &str)> = view::offered_backends(m)
            .into_iter()
            .map(|b| (b, backends::label(b)))
            .collect();
        let others: Vec<&str> = [
            (copilot, "GitHub Copilot"),
            (codex, "Codex"),
            (antigravity, "Google Antigravity"),
            (opencode, "OpenCode"),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| n)
        .collect();
        let note = format!(
            "A folder's new sessions start on the agent last used there; branches always run on their parent's. {} {} your own sign-ins and models.",
            listed(others.clone()),
            if others.len() == 1 { "uses" } else { "use" }
        );
        new_sessions.push(row("Agent", &note, &agents, settings::DEFAULT_BACKEND));
    }
    // Each agent has its own permission modes, beside its model.
    new_sessions.push(row(
        if other_agents {
            "Claude Code permissions"
        } else {
            "Permission mode"
        },
        "Branches inherit their parent's mode.",
        backends::permission_modes(backends::CLAUDE),
        settings::DEFAULT_PERMISSION_MODE,
    ));
    new_sessions.push(setting(
        if other_agents {
            "Claude model"
        } else {
            "Model"
        },
        "Change it per thread from the composer; branches inherit their parent's.",
        model_rows(
            s,
            Some(model),
            "set-default_model-",
            dark,
            backends::CLAUDE,
            false,
            pick_model(settings::DEFAULT_MODEL),
        ),
        dark,
        narrow,
    ));
    if copilot {
        // Copilot's two settings: how it works, and what it may do
        // without asking.
        let autopilot = m.setting(settings::COPILOT_AGENT_MODE) == "autopilot";
        new_sessions.push(row(
            "Copilot agent mode",
            "Interactive works with you turn by turn; Plan drafts a plan before it changes anything; Autopilot keeps going until the task is done. Branches inherit their parent's.",
            backends::COPILOT_AGENT_MODES,
            settings::COPILOT_AGENT_MODE,
        ));
        new_sessions.push(row(
            "Copilot permissions",
            if autopilot {
                "Autopilot turns on Allow all, also under Copilot's default; pick Ask or Assisted to keep reviewing its requests. Assisted lets Copilot's own review approve what it judges safe."
            } else {
                "Copilot's default follows Copilot's own settings. Assisted lets Copilot's own review approve what it judges safe and asks about the rest; Allow all approves every tool, path and URL. Branches inherit their parent's."
            },
            backends::permission_modes(backends::COPILOT),
            settings::COPILOT_PERMISSION_MODE,
        ));
        new_sessions.push(setting(
            "Copilot model",
            "Which models you can use depends on your Copilot plan.",
            model_rows(
                s,
                Some(m.setting(settings::COPILOT_DEFAULT_MODEL)),
                "set-copilot_default_model-",
                dark,
                backends::COPILOT,
                false,
                pick_model(settings::COPILOT_DEFAULT_MODEL),
            ),
            dark,
            narrow,
        ));
    }
    if codex {
        new_sessions.push(row(
            "Codex permissions",
            "Codex's default follows your ~/.codex/config.toml. Workspace edits the project and asks before going outside it; Auto-review lets Codex's reviewer model answer its requests; Full access runs without a sandbox. Branches inherit their parent's.",
            backends::permission_modes(backends::CODEX),
            settings::CODEX_PERMISSION_MODE,
        ));
        new_sessions.push(setting(
            "Codex model",
            "Which models you can use depends on your ChatGPT plan or API key.",
            model_rows(
                s,
                Some(m.setting(settings::CODEX_DEFAULT_MODEL)),
                "set-codex_default_model-",
                dark,
                backends::CODEX,
                false,
                pick_model(settings::CODEX_DEFAULT_MODEL),
            ),
            dark,
            narrow,
        ));
    }
    if antigravity {
        new_sessions.push(row(
            "Antigravity permissions",
            "Antigravity's default follows the Antigravity CLI's own settings. Accept edits lets it change files without asking; Auto lets it decide what needs your approval; Plan drafts a plan before it changes anything. Branches inherit their parent's.",
            backends::permission_modes(backends::ANTIGRAVITY),
            settings::ANTIGRAVITY_PERMISSION_MODE,
        ));
        new_sessions.push(setting(
            "Antigravity model",
            "Which models you can use depends on your Google AI plan.",
            model_rows(
                s,
                Some(m.setting(settings::ANTIGRAVITY_DEFAULT_MODEL)),
                "set-antigravity_default_model-",
                dark,
                backends::ANTIGRAVITY,
                false,
                pick_model(settings::ANTIGRAVITY_DEFAULT_MODEL),
            ),
            dark,
            narrow,
        ));
    }
    if opencode {
        new_sessions.push(row(
            "OpenCode agent",
            "OpenCode's default follows its own config. Build works on your files; Plan only reads and plans. What each may do without asking is set in OpenCode's `permission` config. Branches inherit their parent's.",
            backends::permission_modes(backends::OPENCODE),
            settings::OPENCODE_PERMISSION_MODE,
        ));
        new_sessions.push(setting(
            "OpenCode model",
            "Every model of the providers OpenCode is set up for. Search, or open a provider.",
            model_rows(
                s,
                Some(m.setting(settings::OPENCODE_DEFAULT_MODEL)),
                "set-opencode_default_model-",
                dark,
                backends::OPENCODE,
                false,
                pick_model(settings::OPENCODE_DEFAULT_MODEL),
            ),
            dark,
            narrow,
        ));
    }
    new_sessions.push(setting(
        "Effort",
        "Higher effort thinks longer and uses more of your usage.",
        vec![effort_row(
            None,
            Some(effort),
            "set-default_effort-",
            dark,
            &view::thread_efforts(backends::CLAUDE, &[]),
            pick_model(settings::DEFAULT_EFFORT),
        )],
        dark,
        narrow,
    ));

    // The navigator's agent and model (docs/NAVIGATOR.md), for each side
    // when there are work windows. Empty settings: Claude, on Opus.
    let mut navigator = Vec::new();
    if m.has_feature(features::NAVIGATOR) {
        use burrow_protocol::navigator as nav;
        navigator.push(settings_section("Navigator", dark));
        let work_window = m.has_feature(features::WORK_WINDOW);
        let sides: &[(&str, &'static str, &'static str)] = if work_window {
            &[("work", nav::WORK_BACKEND_SETTING, nav::WORK_MODEL_SETTING)]
        } else if m.has_feature(features::PROFILES) {
            &[
                ("hobby", nav::BACKEND_SETTING, nav::MODEL_SETTING),
                ("work", nav::WORK_BACKEND_SETTING, nav::WORK_MODEL_SETTING),
            ]
        } else {
            &[("", nav::BACKEND_SETTING, nav::MODEL_SETTING)]
        };
        let all_agents = view::offered_backends(m);
        for (side, backend_key, model_key) in sides {
            let side_agents: Vec<&'static str> = if *side == "work" && !work_window {
                let cleared: Vec<&'static str> = all_agents
                    .iter()
                    .copied()
                    .filter(|b| m.has_feature(&features::cleared(b)))
                    .collect();
                if cleared.is_empty() {
                    all_agents.clone()
                } else {
                    cleared
                }
            } else {
                all_agents.clone()
            };
            let want = m.setting(backend_key);
            let backend = side_agents
                .iter()
                .copied()
                .find(|b| *b == want)
                .or_else(|| {
                    side_agents
                        .iter()
                        .copied()
                        .find(|b| *b == backends::CLAUDE)
                })
                .or_else(|| side_agents.first().copied())
                .unwrap_or(backends::CLAUDE)
                .to_string();
            let for_side = |what: &str| match *side {
                "" => format!("Navigator {what}"),
                s => format!("Navigator {what} ({s})"),
            };
            if side_agents.len() > 1 {
                let mut opts = rune::row().gap(6.0).flex_wrap();
                for b in &side_agents {
                    let v = (*b).to_string();
                    let changed = v != backend;
                    let bk = *backend_key;
                    let mk = *model_key;
                    opts = opts.child(
                        choice(backends::label(b), format!("set-{bk}-{b}"), !changed, dark)
                            .on_press(move |s: &mut State| {
                                if changed {
                                    if let Some(e) =
                                        s.model.settings.iter_mut().find(|(k, _)| k == mk)
                                    {
                                        e.1.clear();
                                    }
                                }
                                set_setting(s, bk, &v);
                            }),
                    );
                }
                navigator.push(setting(
                    &for_side("agent"),
                    "The agent that keeps the navigator's graph. A change applies from the next turn.",
                    vec![opts],
                    dark,
                    narrow,
                ));
            }
            let current = Some(m.setting(model_key))
                .filter(|v| !v.is_empty())
                .unwrap_or(if view::is_claude(&backend) {
                    nav::DEFAULT_MODEL
                } else {
                    ""
                });
            navigator.push(setting(
                &for_side("model"),
                "A strong model works out goals best. Unset, Claude runs on Opus.",
                model_rows(
                    s,
                    Some(current),
                    &format!("set-{model_key}-"),
                    dark,
                    &backend,
                    false,
                    pick_model(model_key),
                ),
                dark,
                narrow,
            ));
        }
    }

    // This computer's, unlike the rest: the editor runs where the window is.
    let mut editor_choices = rune::row().gap(6.0).flex_wrap();
    for (e, _) in &s.editors.found {
        let id = e.id;
        let current = s.editors.current().is_some_and(|(c, _)| c.id == id);
        editor_choices = editor_choices.child(
            choice(e.name, format!("set-editor-{id}"), current, dark)
                .on_press(move |s: &mut State| s.choose_editor(id)),
        );
    }
    let mut system = vec![settings_section("System", dark)];
    if !s.editors.found.is_empty() {
        system.push(setting(
            "Code editor",
            "Opens the files in conversations, and the folder an agent works in unless you picked another app for that project (the arrow beside its button). For this computer only.",
            vec![editor_choices],
            dark,
            narrow,
        ));
    }
    system.extend([
        row(
            &format!(
                "Show all {} sessions",
                listed(
                    [
                        (true, "Claude Code"),
                        (copilot, "Copilot"),
                        (codex, "Codex"),
                        (antigravity, "Antigravity"),
                        (opencode, "OpenCode"),
                    ]
                    .into_iter()
                    .filter(|(on, _)| *on)
                    .map(|(_, n)| n)
                    .collect()
                )
            ),
            "Every session appears here, grouped by project, and stays in sync as you use it elsewhere.",
            &on_off,
            settings::MIRROR_SESSIONS,
        ),
        row(
            "Stop idle Claude processes after",
            "They resume on the next message.",
            &[("60", "1 min"), ("300", "5 min"), ("900", "15 min"), ("3600", "1 h")],
            settings::IDLE_TIMEOUT_SECS,
        ),
        setting(
            "Phone",
            "",
            vec![
                text("burrowd serves the phone UI itself. Reach it over Tailscale with HTTPS (the microphone needs it): run `tailscale serve --bg 7878`, then `burrowd token --qr --host https://<machine>.<tailnet>.ts.net` and open the link on the phone.")
                    .font(ty::SMALL)
                    .color(t.text_secondary)
                    .wrap()
                    .pt(if narrow { 0.0 } else { 6.0 }),
            ],
            dark,
            narrow,
        ),
    ]);

    let page = col()
        .w_full()
        .gap(6.0)
        .children(appearance)
        .children(conversations)
        .children(new_sessions)
        .children(navigator)
        .children(system);
    // Scrolls within the modal: the page is taller than a laptop screen.
    col()
        .key("settings-scroll")
        .w_full()
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(page)
}
