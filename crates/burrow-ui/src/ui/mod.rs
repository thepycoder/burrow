//! Views. Desktop layout follows SPEC §6.1:
//!
//! ```text
//! ┌ left bar ┬ header: breadcrumb ─ actions ┬ right bar ┐
//! │ ACTIVE   │ [parent pane │] conversation │ cards     │
//! │ TREES    ├──────────────────────────────┤ (synced)  │
//! │ footer   │ composer                     │           │
//! └──────────┴──────────────────────────────┴───────────┘
//! ```
//!
//! Below [`crate::NARROW_W`] (phone, SPEC §6.10) there is no right bar and
//! the left bar is a drawer opened from the header.

mod composer;
mod conv;
mod left;
mod overlays;
mod right;

use burrow_client::view::{self, HighlightStyle};
use burrow_protocol::{ClientMsg, ThreadState, palette};
use rune::tok::{self, Theme, type_};
use rune::{Color, Cursor, Cx, El, Tx, col, el, row, text, text_input};

use crate::{NARROW_W, State};

pub use conv::{highlight_key, scroll_key};

pub(crate) const LEFT_W: f32 = 260.0;
pub(crate) const RIGHT_W: f32 = 290.0;

pub(crate) fn rgb(c: u32) -> Color {
    rune::color::hex(&format!("#{c:06x}")).unwrap_or(Color {
        r: 0.5,
        g: 0.5,
        b: 0.5,
        a: 1.0,
    })
}

pub(crate) fn swatch_rgb(key: Option<&str>, dark: bool) -> Option<Color> {
    key.and_then(palette::swatch)
        .map(|sw| rgb(if dark { sw.dark } else { sw.light }))
}

pub(crate) fn style_color(style: &HighlightStyle, dark: bool) -> Color {
    rgb(style.paint(dark).fill)
}

pub(crate) fn state_color(state: ThreadState, dark: bool) -> Color {
    match state {
        ThreadState::Error => rgb(if dark {
            palette::ERROR_DARK
        } else {
            palette::ERROR_LIGHT
        }),
        _ => rgb(if dark {
            palette::PENDING_DARK
        } else {
            palette::PENDING_LIGHT
        }),
    }
}

/// Colour of a thread everywhere it appears (dot, card bar, crumb): its
/// identity colour once it has one, else its state colour.
pub(crate) fn thread_color(t: &burrow_protocol::Thread, dark: bool) -> Color {
    match (t.state, view::thread_rgb(t, dark)) {
        (ThreadState::Idle, Some(c)) => rgb(c),
        (s, _) => state_color(s, dark),
    }
}

pub(crate) fn dot(c: Color, size: f32) -> El {
    el().size(size, size).radius(size / 2.0).fill(c)
}

/// A state marker: pulsing dot (running), ring (needs input), red dot
/// (error) or the identity colour.
pub(crate) fn marker(t: &burrow_protocol::Thread, dark: bool, size: f32) -> El {
    let c = thread_color(t, dark);
    match t.state {
        ThreadState::Running => dot(c, size).looping(rune::LoopSpec::opacity(1.6, 0.0, 0.25, 1.0)),
        ThreadState::NeedsInput => el()
            .size(size, size)
            .radius(size / 2.0)
            .border(1.5, tok::theme(dark).text),
        _ => dot(c, size),
    }
}

/// A small text button.
pub(crate) fn button(label: impl Into<String>, key: impl Into<String>, dark: bool) -> El {
    let t = tok::theme(dark);
    let label = label.into();
    text(label.clone())
        .font(type_::LABEL)
        .color(t.text)
        .padding(6.0)
        .radius(6.0)
        .border(1.0, t.card_border)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label)
        .key(key.into())
}

/// A borderless link-style button.
pub(crate) fn link(label: impl Into<String>, key: impl Into<String>, dark: bool) -> El {
    let t = tok::theme(dark);
    let label = label.into();
    text(label.clone())
        .font(type_::LABEL)
        .color(t.text_secondary)
        .padding(4.0)
        .radius(4.0)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label)
        .key(key.into())
}

/// One option of a segmented choice.
pub(crate) fn choice(label: &str, key: String, on: bool, dark: bool) -> El {
    let t = tok::theme(dark);
    let e = text(label.to_string())
        .font(type_::LABEL)
        .padding(6.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string())
        .key(key);
    if on {
        e.fill(t.text).color(t.bg)
    } else {
        e.color(t.text)
            .border(1.0, t.card_border)
            .hover_fill(t.hover)
    }
}

pub fn root(s: &State, cx: &mut Cx<State>) -> El {
    let dark = s.model.dark_with(cx.system_dark());
    let t = tok::theme(dark);
    let narrow = cx.layout_with("root", |r| r[2] < NARROW_W).unwrap_or(false);
    s.narrow.set(narrow);
    let mut main = row().w_full().h_full().fill(t.bg);
    if !narrow && s.left_open {
        main = main.child(left::bar(s, dark).w(LEFT_W));
    }
    main = main.child(center(s, cx, dark, narrow));
    if !narrow {
        main = main.child(right::bar(s, cx, dark));
    }
    let mut root = el().key("root").w_full().h_full().child(main);
    if narrow && s.drawer {
        root = root.child(drawer(s, dark));
    }
    if let Some(tb) = overlays::branch_toolbar(s, cx, dark) {
        root = root.child(tb);
    }
    if let Some(o) = s.overlay {
        root = root.child(overlays::modal(s, o, dark));
    }
    root
}

fn drawer(s: &State, dark: bool) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .key("drawer")
        .child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(Color {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.45,
                })
                .on_press(|s: &mut State| s.drawer = false),
        )
        .child(
            left::bar(s, dark)
                .absolute(0.0, 0.0)
                .w(LEFT_W.min(300.0))
                .h_full(),
        )
}

// ---------------------------------------------------------------- centre

fn center(s: &State, cx: &mut Cx<State>, dark: bool, narrow: bool) -> El {
    let t = tok::theme(dark);
    let mut c = col().key("center").grow(1.0).h_full().min_h(0.0).min_w(0.0);
    if let Some(e) = &s.error {
        c = c.child(error_banner(e, dark));
    }
    if let Some(cwd) = &s.new_root {
        return c
            .child(header_bar(dark).child(menu_button(narrow, s.left_open, dark)).child(
                text(format!("New session in {cwd}"))
                    .font(type_::TITLE)
                    .color(t.text)
                    .truncate(),
            ))
            .child(
                col()
                    .grow(1.0)
                    .min_h(0.0)
                    .w_full()
                    .center()
                    .gap(8.0)
                    .child(
                        text("Type the first message below. Claude Code runs in this directory with your usual setup.")
                            .color(t.text_secondary)
                            .wrap()
                            .max_w(520.0),
                    )
                    .child(link("Cancel", "new-root-cancel", dark).on_press(|s: &mut State| s.new_root = None)),
            )
            .child(composer::composer(s, None, dark));
    }
    let Some(focus) = s.focused().map(str::to_string) else {
        return c
            .child(header_bar(dark).child(menu_button(narrow, s.left_open, dark)))
            .child(
                col()
                    .grow(1.0)
                    .w_full()
                    .center()
                    .gap(10.0)
                    .child(
                        text(if s.status.is_empty() {
                            "No thread open".to_string()
                        } else {
                            s.status.clone()
                        })
                        .color(t.text_secondary),
                    )
                    .child(
                        row()
                            .gap(8.0)
                            .child(button("+ New session", "empty-new", dark).on_press(
                                |s: &mut State| s.show_overlay(crate::Overlay::NewSession),
                            ))
                            .child(
                                button("Import a Claude Code session", "empty-import", dark)
                                    .on_press(|s: &mut State| {
                                        s.show_overlay(crate::Overlay::Import)
                                    }),
                            ),
                    ),
            );
    };
    c = c.child(header(s, &focus, dark, narrow));
    let mut panes = row().grow(1.0).min_h(0.0).w_full();
    if !narrow
        && let Some(p) = s.split_parent.as_deref()
        && s.model.thread(p).is_some()
    {
        panes = panes
            .child(conv::pane(s, cx, p, conv::PaneRole::SplitParent, dark))
            .child(el().w(1.0).h_full().fill(t.separator));
    }
    panes = panes.child(conv::pane(s, cx, &focus, conv::PaneRole::Focused, dark));
    c.child(panes)
        .child(composer::composer(s, Some(&focus), dark))
}

fn header_bar(dark: bool) -> El {
    let t = tok::theme(dark);
    row()
        .key("header")
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator)
}

fn menu_button(narrow: bool, left_open: bool, dark: bool) -> El {
    if narrow {
        link("\u{2630}", "menu", dark).on_press(|s: &mut State| s.drawer = true)
    } else if !left_open {
        link("\u{2630}", "menu", dark).on_press(|s: &mut State| s.left_open = true)
    } else {
        el()
    }
}

/// Breadcrumb (root → focus, tinted crumbs) plus the thread's actions:
/// rename, re-roll colour, bring back, Up (SPEC §6.7, §6.8).
fn header(s: &State, focus: &str, dark: bool, narrow: bool) -> El {
    let t: Theme = tok::theme(dark);
    let mut r = header_bar(dark).child(menu_button(narrow, s.left_open, dark));
    let crumbs = view::breadcrumb(&s.model, focus);
    let n = crumbs.len();
    // On a phone only the last two crumbs fit.
    let skip = if narrow { n.saturating_sub(2) } else { 0 };
    let mut trail = row().gap(6.0).center_y().shrink().min_w(0.0);
    for (i, cr) in crumbs.into_iter().enumerate().skip(skip) {
        if i > skip {
            trail = trail.child(text("\u{25b8}").color(t.text_secondary));
        }
        let last = i + 1 == n;
        if last && s.renaming.as_deref() == Some(focus) {
            let id = focus.to_string();
            trail = trail.child(
                text_input(&s.rename_edit, type_::LABEL)
                    .key("rename-input")
                    .label("Thread title")
                    .w(240.0)
                    .padding(4.0)
                    .radius(4.0)
                    .border(1.0, t.card_border)
                    .on_edit(|s: &mut State| &mut s.rename_edit)
                    .on_submit(move |s: &mut State, _tx: &mut Tx| {
                        let title = s.rename_edit.text.trim().to_string();
                        if !title.is_empty() {
                            s.send(ClientMsg::SetTitle {
                                thread: id.clone(),
                                title,
                            });
                        }
                        s.renaming = None;
                    })
                    .on_escape(|s: &mut State, _tx: &mut Tx| s.renaming = None),
            );
            continue;
        }
        let id = cr.thread_id.clone();
        let mut crumb = row()
            .gap(4.0)
            .center_y()
            .shrink()
            .min_w(0.0)
            .cursor(Cursor::Pointer)
            .key(format!("crumb-{}", cr.thread_id))
            .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx));
        if let Some(c) = swatch_rgb(cr.color.as_deref(), dark) {
            crumb = crumb.child(dot(c, 7.0));
        }
        crumb = crumb.child(
            text(cr.label)
                .font(if last { type_::TITLE } else { type_::LABEL })
                .color(if last { t.text } else { t.text_secondary })
                .truncate(),
        );
        trail = trail.child(crumb);
    }
    r = r.child(trail).child(el().grow(1.0));
    let th = s.model.thread(focus);
    if !narrow && s.renaming.is_none() {
        let id = focus.to_string();
        let title = th.and_then(|t| t.title.clone()).unwrap_or_default();
        r = r.child(link("Rename", "rename", dark).on_press_tx(
            move |s: &mut State, tx: &mut Tx| {
                s.renaming = Some(id.clone());
                s.rename_edit = rune::TextEdit::new(title.clone());
                tx.focus("rename-input", false);
            },
        ));
    }
    // Jump to the same session in a terminal: `claude --resume` (SPEC §5.5).
    if let Some(t) = th.filter(|t| !t.session_id.is_empty())
        && !narrow
    {
        let cmd = format!(
            "cd {} && claude --resume {}",
            shell_quote(&t.cwd),
            t.session_id
        );
        r = r.child(
            link("Copy resume command", "copy-resume", dark)
                .label("Copy the claude --resume command for this session")
                .on_press_tx(move |_s: &mut State, tx: &mut Tx| tx.copy(cmd.clone())),
        );
    }
    if th.is_some_and(|t| t.color.is_some()) && !narrow {
        let id = focus.to_string();
        r = r.child(
            link("\u{21bb} Colour", "reroll", dark).on_press(move |s: &mut State| {
                s.send(ClientMsg::RerollColor { thread: id.clone() });
            }),
        );
    }
    if th.is_some_and(|t| t.parent_id.is_some()) {
        let child = focus.to_string();
        r = r.child(
            button("Bring back", "bring-back", dark).on_press(move |s: &mut State| {
                s.send(ClientMsg::BringBack {
                    thread: child.clone(),
                });
            }),
        );
        let n = view::unread_descendants(&s.model, focus);
        let label = if n > 0 {
            format!("\u{2191} Up ({n})")
        } else {
            "\u{2191} Up".into()
        };
        r = r.child(
            button(label, "up", dark).on_press_tx(|s: &mut State, tx: &mut Tx| {
                if let Some(target) = s.nav.up(&s.model) {
                    s.go(target, tx);
                }
            }),
        );
    }
    r
}

/// `s` as one POSIX shell word.
fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+,:@%".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn error_banner(msg: &str, dark: bool) -> El {
    let t = tok::theme(dark);
    row()
        .key("error-banner")
        .w_full()
        .gap(8.0)
        .padding(8.0)
        .center_y()
        .fill(state_color(ThreadState::Error, dark).alpha(0.18))
        .child(
            text(msg.to_string())
                .font(type_::LABEL)
                .color(t.text)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(link("\u{2715}", "error-dismiss", dark).on_press(|s: &mut State| s.error = None))
}
