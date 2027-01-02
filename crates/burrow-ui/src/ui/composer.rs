//! The composer: identical in every thread (SPEC §6.2 step 3), whether it
//! sends a message, a branch's first question, a checkpoint branch's first
//! message or a new session's first prompt. A rounded card: attach, the
//! input and the dictation mic on top (files can also be dropped anywhere
//! over the conversation), then the model picker, Ultracode, Branch from
//! here, Stop and Send.

use burrow_client::view;
use burrow_protocol::{ClientMsg, QueuedMessage, backends, settings};
use rune::{Cursor, Cx, El, ScrollSpec, Tx, col, el, icon, row, text, text_input};

use super::theme::{self as th, ty};
use super::{effort_row, icons, model_rows, permission_rows, swatch_rgb};
use crate::{PendingBranch, State};

/// A queued reply above the input: "Queued", its text, Edit, Send now
/// and cancel. Send now adds it to the running turn when the agent takes
/// messages during a turn (`steer`, [`burrow_protocol::Thread::steerable`]);
/// otherwise it reads "Stop and send": it stops the turn so the reply goes
/// out next.
/// `waits`: the marked branches whose conclusion it waits for, if that
/// (and not a turn) holds it.
fn queued_card(
    thread: &str,
    q: &QueuedMessage,
    steer: bool,
    waits: Option<&str>,
    narrow: bool,
    t: &th::Theme,
) -> El {
    let (edit_thread, edit_q) = (thread.to_string(), q.clone());
    let (now_thread, now_id) = (thread.to_string(), q.id.clone());
    let (cancel_thread, cancel_id) = (thread.to_string(), q.id.clone());
    let edit_key = format!("queued-edit-{}", q.id);
    let edit = if narrow {
        th::icon_button(&icons::PENCIL, "Edit", edit_key, t)
    } else {
        th::ghost("Edit", Some(&icons::PENCIL), edit_key, t)
    };
    let now_key = format!("queued-now-{}", q.id);
    let (now_label, now_icon) = if steer || waits.is_some() {
        ("Send now", &icons::SEND)
    } else {
        ("Stop and send", &icons::STOP)
    };
    let now = if narrow {
        th::icon_button(now_icon, now_label, now_key, t)
    } else {
        th::ghost(now_label, Some(now_icon), now_key, t)
    };
    row()
        .key(format!("queued-{}", q.id))
        .gap(8.0)
        .padding(5.0)
        .pl(10.0)
        .pr(5.0)
        .radius(10.0)
        .fill(t.raised)
        .center_y()
        .child(
            text(match waits {
                Some(w) => format!("Waits for the conclusion of {w}"),
                None => "Queued".into(),
            })
            .font(ty::SMALL)
            .color(t.text3)
            .truncate()
            .max_w(220.0),
        )
        .child(
            text(match view::words(&q.text, 40) {
                w if w.is_empty() => files_note(q.attachments.len()),
                w => w,
            })
            .font(ty::UI)
            .color(t.text)
            .truncate()
            .grow(1.0)
            .min_w(0.0),
        )
        .children((!q.text.is_empty() && !q.attachments.is_empty()).then(|| {
            text(files_note(q.attachments.len()))
                .font(ty::SMALL)
                .color(t.text3)
        }))
        .child(edit.on_press(move |s: &mut State| s.edit_queued(&edit_thread, edit_q.clone())))
        .child(now.on_press(move |s: &mut State| {
            s.send(ClientMsg::SendQueuedNow {
                thread: now_thread.clone(),
                id: now_id.clone(),
            });
        }))
        .child(
            th::icon_button(
                &icons::CLOSE,
                "Don't send",
                format!("queued-cancel-{}", q.id),
                t,
            )
            .on_press(move |s: &mut State| {
                s.send(ClientMsg::RemoveQueued {
                    thread: cancel_thread.clone(),
                    id: cancel_id.clone(),
                });
            }),
        )
}

/// "1 file", "3 files".
fn files_note(n: usize) -> String {
    format!("{n} {}", if n == 1 { "file" } else { "files" })
}

/// The input's height before it scrolls, at the least (a short window).
const MIN_CAP: f32 = 120.0;
/// The least the model menu's choices get before they scroll.
const MENU_CAP: f32 = 240.0;

/// `narrow`: the phone layout, where the controls show as icons.
pub fn composer(
    s: &State,
    cx: &mut Cx<State>,
    focus: Option<&str>,
    dark: bool,
    narrow: bool,
) -> El {
    let t = th::theme(dark);
    let mut card = col()
        .key("composer-card")
        .w_full()
        .max_w(820.0)
        .gap(8.0)
        .padding(10.0)
        .px(12.0)
        .radius(18.0);
    // Lit while files dragged from another app hover the conversation.
    card = if s.drop_hover {
        card.fill(t.accent_soft()).border(1.5, t.accent)
    } else {
        card.fill(t.card).border(1.0, t.card_border)
    };

    // The agent's plan, then the thread's background tasks (subagents,
    // commands, workflows).
    if let Some(thread) = focus.and_then(|f| s.model.thread(f))
        && s.new_root.is_none()
    {
        if let Some(p) = super::plan::panel(s, thread, &t) {
            card = card.child(p);
        }
        if let Some(p) = super::tasks::panel(s, thread, &t) {
            card = card.child(p);
        }
    }

    // What the message will start (a branch, a checkpoint), with Cancel.
    let banner = |glyph: &'static rune::Icon, label: String| {
        row()
            .gap(8.0)
            .padding(6.0)
            .px(10.0)
            .radius(10.0)
            .center_y()
            .fill(t.accent_soft())
            .child(icon(glyph, 15.0).color(t.accent))
            .child(
                text(label)
                    .font(ty::UI)
                    .color(t.text)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(
                th::ghost("Cancel", None, "branch-cancel", &t).on_press(|s: &mut State| {
                    s.branch = None;
                    s.switch_to = None;
                }),
            )
    };
    match &s.branch {
        Some(PendingBranch::Passage(sel)) => {
            card = card.child(banner(
                &icons::BRANCH,
                format!(
                    "Branch from \u{201c}{}\u{201d}",
                    view::words(&sel.quote, 12)
                ),
            ))
        }
        Some(PendingBranch::Checkpoint { at: None, .. }) => {
            card = card.child(banner(
                &icons::BRANCH,
                "New branch from the end of this conversation \u{2014} this thread stays as it is"
                    .into(),
            ))
        }
        Some(PendingBranch::Checkpoint {
            parent,
            at: Some(at),
        }) => {
            let reply = s
                .model
                .transcript(parent)
                .and_then(|t| t.message(at))
                .map(|m| view::words(&view::one_line(&m.markdown, 200), 10))
                .unwrap_or_default();
            card = card.child(banner(
                &icons::BRANCH,
                format!(
                    "New branch after \u{201c}{reply}\u{201d} \u{2014} this thread stays as it is"
                ),
            ))
        }
        None => {}
    }

    // Marked branches (docs/CONCLUSIONS.md): what the thread will be told
    // of each with the next message. And in a concluded branch, whether
    // the next message refines its conclusion.
    if let Some(f) = focus.filter(|_| s.new_root.is_none()) {
        let card_row = |key: String, color: Option<&str>| {
            row()
                .key(key)
                .gap(8.0)
                .padding(5.0)
                .pl(10.0)
                .pr(5.0)
                .radius(10.0)
                .fill(t.raised)
                .center_y()
                .child(
                    el().w(3.0)
                        .h(18.0)
                        .radius(1.5)
                        .fill(swatch_rgb(color, dark).unwrap_or(t.separator)),
                )
        };
        for b in s.model.marked_children(f) {
            use burrow_protocol::Concluding;
            let label = view::label(b, 6);
            let (status, redo, failed) = match (&b.concluding, &b.conclusion) {
                (Some(Concluding::Writing), _) => ("writing its conclusion\u{2026}", false, false),
                (Some(Concluding::Waiting), _) => ("concludes after its turn", false, false),
                (Some(Concluding::Failed { .. }), _) => ("conclusion failed", true, true),
                (None, Some(c)) if c.stale => ("continued after its conclusion", true, false),
                (None, Some(_)) => ("conclusion ready", false, false),
                (None, None) => ("no conclusion", true, false),
            };
            let (redo_id, unmark_id) = (b.id.clone(), b.id.clone());
            let mut chip = card_row(format!("marked-{}", b.id), b.color.as_deref())
                .child(text(label).font(ty::UI).color(t.text).truncate().min_w(0.0))
                .child({
                    let mut st = text(status)
                        .font(ty::SMALL)
                        .color(if failed { t.danger } else { t.text3 })
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0);
                    if matches!(b.concluding, Some(Concluding::Writing)) {
                        st = st.looping(super::THINKING.spec());
                    }
                    st
                });
            if redo {
                chip = chip.child(
                    th::ghost(
                        if failed { "Retry" } else { "Conclude" },
                        Some(&icons::CHECK),
                        format!("marked-conclude-{}", b.id),
                        &t,
                    )
                    .on_press(move |s: &mut State| s.conclude(&redo_id)),
                );
            }
            card = card.child(
                chip.child(
                    th::icon_button(
                        &icons::CLOSE,
                        "Unmark",
                        format!("marked-unmark-{}", b.id),
                        &t,
                    )
                    .on_press(move |s: &mut State| s.toggle_marked(&unmark_id)),
                ),
            );
        }
        if s.refining(f)
            && let Some(c) = s.model.thread(f).and_then(|t| t.conclusion.as_ref())
        {
            let (id, uuid) = (f.to_string(), c.message_uuid.clone());
            card = card.child(
                card_row(
                    "refining".into(),
                    s.model.thread(f).and_then(|t| t.color.as_deref()),
                )
                .child(
                    text("Refines the conclusion: its reply replaces it")
                        .font(ty::SMALL)
                        .color(t.text3)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    th::icon_button(
                        &icons::CLOSE,
                        "Send an ordinary message instead",
                        "refining-off",
                        &t,
                    )
                    .on_press(move |s: &mut State| {
                        s.no_refine.insert(id.clone(), uuid.clone());
                    }),
                ),
            );
        }
    }

    // Replies sent during the turn, waiting for it to end: each goes out as
    // a turn of its own, in order. Edit takes one back into the composer.
    if let Some(f) = focus
        && let Some(thread) = s.model.thread(f)
        && s.new_root.is_none()
    {
        // Not held by a turn but by marked branches' conclusions.
        let waits = (!thread.state.is_busy())
            .then(|| {
                let names: Vec<String> = s
                    .model
                    .awaited_conclusions(f)
                    .into_iter()
                    .map(|b| view::label(b, 5))
                    .collect();
                (!names.is_empty()).then(|| names.join(", "))
            })
            .flatten();
        for q in &thread.queued {
            card = card.child(queued_card(
                f,
                q,
                thread.steerable,
                waits.as_deref(),
                narrow,
                &t,
            ));
        }
    }

    // Comments on passages, sent before the text.
    if let Some(p) = super::comments::pills(s, dark) {
        card = card.child(p);
    }

    // Attached files, as removable chips; images with a thumbnail.
    if !s.attachments.is_empty() {
        let mut files = row().gap(6.0).flex_wrap();
        for (i, path) in s.attachments.iter().enumerate() {
            let name = view::folder_name(path);
            let thumb = match s.images.local(path) {
                Some(img) => el()
                    .key(format!("attachment-thumb-{i}"))
                    .size(crate::images::CHIP_PT, crate::images::CHIP_PT)
                    .ml(-4.0)
                    .radius(5.0)
                    .fill(t.card)
                    .pixels_fit(img.pixels(), rune::SurfaceFit::Fill),
                None => icon(&icons::FILE, 13.0).color(t.text_secondary),
            };
            files = files.child(
                row()
                    .key(format!("attachment-{i}"))
                    .gap(5.0)
                    .padding(4.0)
                    .px(8.0)
                    .radius(8.0)
                    .center_y()
                    .fill(t.raised)
                    .child(thumb)
                    .child(text(name).font(ty::SMALL).color(t.text))
                    .child(
                        el().size(18.0, 18.0)
                            .radius(5.0)
                            .center()
                            .hover_fill(t.hover)
                            .cursor(Cursor::Pointer)
                            .role("button")
                            .label("Remove attachment")
                            .child(icon(&icons::CLOSE, 12.0).color(t.text_secondary))
                            .on_press(move |s: &mut State| {
                                if i < s.attachments.len() {
                                    s.attachments.remove(i);
                                }
                            }),
                    ),
            );
        }
        card = card.child(files);
    }

    if let Some(h) = s.selection_hint {
        card = card.child(text(h).font(ty::SMALL).color(t.text3));
    }

    let thread = focus.and_then(|f| s.model.thread(f));
    let busy = thread.is_some_and(|t| t.state.is_busy());
    let new_prompt;
    let placeholder = match (&s.branch, &s.new_root, busy) {
        _ if s.drop_hover => "Drop to attach the files",
        (Some(_), _, _) => "Ask about this\u{2026}",
        (None, Some(_), _) => {
            new_prompt = format!(
                "What should {} work on?",
                backends::short_label(&s.new_session_backend())
            );
            new_prompt.as_str()
        }
        (None, None, true) => "Queue a reply\u{2026} (sent when the current turn ends)",
        (None, None, false) => "Reply\u{2026}",
    };
    // A long prompt scrolls inside the field past 40% of the window (the
    // caret stays in view), and can then be maximized to fill the centre.
    let max = s.composer_max;
    let cap = cx
        .layout_with("root", |r| (r[3] * 0.4).max(MIN_CAP))
        .unwrap_or(320.0);
    let overflows = cx
        .layout_with("composer-input", move |r| r[3] > cap + 0.5)
        .unwrap_or(false);
    let mut input = text_input(&s.composer, ty::INPUT)
        .key("composer-input")
        .label("Message")
        .placeholder(placeholder, t.text3)
        .w_full()
        .padding(4.0)
        .px(4.0)
        .on_edit(|s: &mut State| &mut s.composer)
        .on_submit(|s: &mut State, tx: &mut Tx| s.submit(tx));
    let mut field = col()
        .key("composer-scroll")
        .grow(1.0)
        .min_w(0.0)
        .scroll(ScrollSpec::default());
    if max {
        // The whole area takes clicks, not only the lines written so far.
        if let Some(h) = cx.layout_with("composer-scroll", |r| r[3]) {
            input = input.min_h(h);
        }
        field = field.h_full().min_h(0.0);
    } else {
        field = field.max_h(cap);
    }
    let resize = (max || overflows).then(|| {
        let (glyph, label) = if max {
            (&icons::MINIMIZE, "Restore the message box")
        } else {
            (&icons::MAXIMIZE, "Maximize the message box")
        };
        th::icon_button(glyph, label, "composer-max", &t)
            .help(label)
            .on_press(|s: &mut State| s.composer_max = !s.composer_max)
    });
    // The paperclip sits in the input row, left of the text, where the eye
    // already is when writing; the mic ends it, above Send.
    let mut input_row = row()
        .w_full()
        .gap(4.0)
        .items_start()
        .children(attach_button(&t))
        .child(field.child(takes_pasted_files(input)))
        .children(resize)
        .children(mic(s, &t));
    if max {
        input_row = input_row.grow(1.0).min_h(0.0);
        card = card.grow(1.0).min_h(0.0);
    }
    card = card.child(input_row);

    // Model, effort, permissions and ultracode: those of the composer's
    // thread (a pending branch's parent: see `State::options_thread`), of
    // another agent picked in the composer, or for a new session the defaults.
    let options = focus.and(s.options_thread());
    let options_thread = options.and_then(|f| s.model.thread(f));
    let switch_thread = options_thread.map(|th_| th_.id.as_str());
    let choices = match switch_thread {
        Some(id) => s.switch_choices(id),
        None if view::offered_backends(&s.model).len() > 1 => view::offered_backends(&s.model),
        None => Vec::new(),
    };
    let switching = switch_thread.and_then(|id| s.switch_to_for(id));
    let backend = match (switching, options_thread) {
        (Some(sw), _) => sw.backend.clone(),
        (None, Some(th_)) => th_.backend.clone(),
        (None, None) => s.new_session_backend(),
    };
    let permission = match (switching, options_thread) {
        (Some(sw), _) => Some(
            sw.permission
                .clone()
                .unwrap_or_else(|| view::default_permission_mode(&s.model, &backend)),
        ),
        (None, Some(th_)) => th_.permission_mode.clone(),
        (None, None) => Some(
            s.new_permission
                .clone()
                .unwrap_or_else(|| view::default_permission_mode(&s.model, &backend)),
        ),
    };
    let (model, effort) = match (switching, options_thread) {
        (Some(sw), _) => (
            sw.model.clone().or_else(|| {
                let m = s.model.setting(backends::model_setting(&backend));
                (!m.is_empty()).then(|| m.to_string())
            }),
            sw.effort.clone().or_else(|| {
                let e = s.model.setting(settings::DEFAULT_EFFORT);
                (!e.is_empty()).then(|| e.to_string())
            }),
        ),
        (None, Some(th_)) => (th_.model.clone(), th_.effort.clone()),
        (None, None) => (
            s.new_model.clone().or_else(|| {
                let m = s.model.setting(backends::model_setting(&backend));
                (!m.is_empty()).then(|| m.to_string())
            }),
            s.new_effort.clone().or_else(|| {
                let e = s.model.setting(settings::DEFAULT_EFFORT);
                (!e.is_empty()).then(|| e.to_string())
            }),
        ),
    };
    // The levels on offer: the agent's, or (OpenCode) the model's as its
    // live session reported them, else as the daemon's probe listed them.
    let levels = view::offered_efforts(
        &s.model,
        &backend,
        if switching.is_some() {
            &[]
        } else {
            options_thread.map(|t| t.efforts.as_slice()).unwrap_or(&[])
        },
        model.as_deref(),
    );
    let picks_agent = !choices.is_empty();
    if s.agent_menu && picks_agent {
        card = card.child(agent_menu(s, switch_thread, &choices, &backend, dark));
    }
    if s.model_menu {
        card = card.child(model_menu(
            s,
            if switching.is_some() { None } else { options },
            switching.is_some(),
            s.branch.is_some(),
            model.as_deref(),
            effort.as_deref(),
            &levels,
            permission.as_deref(),
            &backend,
            cap.max(MENU_CAP),
            dark,
        ));
    }

    let mut controls = row().w_full().gap(4.0).center_y();
    // A new session, existing thread or pending branch picks its agent when
    // the daemon offers more than one: the pill opens their list.
    if picks_agent {
        let label = backends::short_label(&backend);
        let help = match (switching, s.branch.is_some()) {
            (Some(sw), true) => format!(
                "This branch runs on {} with the conversation up to here; click to pick another agent",
                backends::label(&sw.backend)
            ),
            (Some(sw), false) => format!(
                "Your next message goes to {} with this whole conversation; click to pick another agent",
                backends::label(&sw.backend)
            ),
            (None, true) => format!(
                "This branch runs on {}; click to pick another agent",
                backends::label(&backend)
            ),
            (None, false) => format!(
                "Runs on {}; click to pick another agent",
                backends::label(&backend)
            ),
        };
        let mut pill = th::pill(label, Some(&icons::AGENTS), "backend", &t);
        if switching.is_some() {
            pill = pill.fill(t.accent_soft());
        }
        controls = controls.child(
            pill.help(help)
                .child(
                    icon(
                        if s.agent_menu {
                            &icons::CHEVRON_DOWN
                        } else {
                            &icons::CHEVRON_RIGHT
                        },
                        12.0,
                    )
                    .color(t.text3),
                )
                .on_press(|s: &mut State| {
                    s.agent_menu = !s.agent_menu;
                    s.model_menu = false;
                }),
        );
    }
    let mut pill_label = view::model_label_for(&s.model, &backend, model.as_deref());
    // Only a level the model offers now (an OpenCode model without it
    // runs on its default).
    if let Some(e) = effort.as_deref()
        && let Some((_, name)) = levels.iter().find(|(v, _)| v == e)
    {
        pill_label.push_str(" \u{00b7} ");
        pill_label.push_str(name);
    }
    if let Some(p) = backends::permission_label(&backend, permission.as_deref()) {
        pill_label.push_str(" \u{00b7} ");
        pill_label.push_str(&p);
    }
    let mut model_pill = th::pill(&pill_label, Some(&icons::SPARK), "model", &t);
    if switching.is_some() {
        model_pill = model_pill.fill(t.accent_soft());
    }
    controls = controls.child(
        model_pill
            .shrink()
            .min_w(0.0)
            .child(
                icon(
                    if s.model_menu {
                        &icons::CHEVRON_DOWN
                    } else {
                        &icons::CHEVRON_RIGHT
                    },
                    12.0,
                )
                .color(t.text3),
            )
            .on_press(|s: &mut State| {
                s.model_menu = !s.model_menu;
                s.agent_menu = false;
                // A fresh search each time the picker opens.
                if s.model_menu {
                    s.model_filter.clear();
                    s.model_provider = None;
                }
            }),
    );
    // How full the thread's context window is.
    if let Some(m) = options_thread
        .filter(|_| switching.is_none())
        .and_then(|th_| super::context::meter(th_, &t))
    {
        controls = controls.child(m);
    }
    let (ultracode, help) = match (switching, options_thread, &s.branch) {
        (Some(sw), _, Some(_)) => (
            sw.ultracode,
            "Ultracode: Claude orchestrates multi-agent workflows in this branch",
        ),
        (Some(sw), _, None) => (
            sw.ultracode,
            "Ultracode: Claude orchestrates multi-agent workflows in the new session",
        ),
        (None, None, _) => (
            s.new_ultracode,
            "Ultracode: Claude orchestrates multi-agent workflows in this session",
        ),
        (None, Some(o), Some(_)) => (
            o.ultracode,
            "Ultracode: Claude orchestrates multi-agent workflows for the thread you branch from, so for the branch too",
        ),
        (None, Some(o), None) => (
            o.ultracode,
            "Ultracode: Claude orchestrates multi-agent workflows for this thread's next turns",
        ),
    };
    // Ultracode is a Claude Code mode.
    if view::is_claude(&backend) {
        controls = controls.child(ultracode_pill(ultracode, help, narrow, &t));
    }
    controls = controls.child(el().grow(1.0));
    if let Some(f) = focus {
        let has_messages = s
            .model
            .transcript(f)
            .is_some_and(|t| !t.messages().is_empty());
        if s.branch.is_none() && has_messages {
            let label = "Branch from here";
            let branch = if narrow {
                th::icon_button(&icons::BRANCH, label, "checkpoint", &t)
            } else {
                th::ghost(label, Some(&icons::BRANCH), "checkpoint", &t)
            };
            controls = controls
                .child(branch.on_press_tx(|s: &mut State, tx: &mut Tx| s.start_checkpoint(tx)));
        }
        if busy {
            let id = f.to_string();
            let stop = if narrow {
                th::icon_button(&icons::STOP, "Stop", "interrupt", &t)
            } else {
                th::secondary("Stop", Some(&icons::STOP), "interrupt", &t)
            };
            controls = controls.child(stop.on_press(move |s: &mut State| s.stop(&id)));
        }
    }
    // While dictating, Send stops the recording and sends once the words
    // are in.
    let dictating = !matches!(s.dictation, crate::dictation::Dictation::Idle);
    let can_send = dictating
        || !s.composer.text.trim().is_empty()
        || !s.attachments.is_empty()
        || !s.comments.is_empty();
    let mut send = th::send_button(can_send, &t);
    if dictating {
        send = send.help("Stop, transcribe and send (Enter)");
    }
    if can_send {
        send = send.on_press_tx(|s: &mut State, tx: &mut Tx| s.submit(tx));
    }
    controls = controls.child(send);
    card = card.child(controls);

    // Centred under the conversation, with a quiet hint below (not on a
    // phone: no Shift key there, and no room).
    let mut c = col()
        .key("composer")
        .w_full()
        .gap(6.0)
        .padding(12.0)
        .px(16.0)
        .items_center()
        .child(card);
    if max {
        c = c.grow(1.0).min_h(0.0);
    }
    if !narrow {
        let hint = recording_hint(s).unwrap_or_else(|| {
            "Enter to send \u{00b7} Shift+Enter for a new line \u{00b7} select any text to branch from it".into()
        });
        c = c.child(text(hint).font(ty::SMALL).color(t.text3));
    }
    c
}

/// The paperclip: picks files to attach (native file dialog).
/// A pasted image (a screenshot) or files copied in a file manager become
/// attachments, as if picked with the paperclip; text pastes as usual.
#[cfg(not(target_arch = "wasm32"))]
fn takes_pasted_files(input: El) -> El {
    input.on_input_paste(|s: &mut State, content, _tx: &mut Tx| {
        if !content.files().is_empty() {
            s.attach_files(content.files().iter().cloned());
        } else if let Some(image) = content.image() {
            s.attach_pasted_image(image.png());
        } else {
            return false;
        }
        true
    })
}

#[cfg(target_arch = "wasm32")]
fn takes_pasted_files(input: El) -> El {
    input
}

#[cfg(not(target_arch = "wasm32"))]
fn attach_button(t: &th::Theme) -> Option<El> {
    let b = th::icon_button(&icons::PAPERCLIP, "Attach files", "attach", t)
        .help("Attach files (or drop them here)")
        .on_press_tx(|_s: &mut State, tx: &mut Tx| {
            let options = rune::FileDialogOptions {
                title: "Attach files".into(),
                ..Default::default()
            };
            tx.open_files(
                options,
                |s: &mut State, result, _tx: &mut Tx| match result {
                    Ok(Some(paths)) => s.attach_files(paths),
                    Ok(None) => {}
                    // No portal, say: shown, so the button doesn't seem dead.
                    Err(e) => s.error = Some(format!("Couldn't open the file picker: {e}")),
                },
            );
        });
    Some(b)
}

/// The web build has no local paths to attach (phones will upload instead).
#[cfg(target_arch = "wasm32")]
fn attach_button(_t: &th::Theme) -> Option<El> {
    None
}

/// The dictation mic at the end of the input row (`crate::dictation`).
/// Recording, it turns accent and pulses beside the elapsed time and a
/// cancel; while the daemon transcribes, "Transcribing…" takes the time's
/// place and the mic rests.
#[cfg(not(target_arch = "wasm32"))]
fn mic(s: &State, t: &th::Theme) -> Option<El> {
    use crate::dictation::{self, Dictation};
    if !s.can_dictate() {
        return None;
    }
    let shortcut = dictation::SHORTCUT.label();
    let cancel = el()
        .key("dictation-cancel")
        .size(22.0, 22.0)
        .radius(999.0)
        .center()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label("Cancel dictation")
        .help("Cancel (Esc)")
        .child(icon(&icons::CLOSE, 12.0).color(t.text_secondary))
        .on_press(|s: &mut State| s.cancel_dictation());
    let status = |key: &'static str| {
        row()
            .key(key)
            .h(30.0)
            .gap(6.0)
            .pl(10.0)
            .pr(4.0)
            .radius(999.0)
            .center_y()
            .fill(t.raised)
    };
    let button = el()
        .key("dictate")
        .size(30.0, 30.0)
        .radius(8.0)
        .center()
        .role("button");
    let toggle = |s: &mut State, tx: &mut Tx| s.toggle_dictation(tx);
    let (status, button) = match &s.dictation {
        Dictation::Idle => (
            None,
            th::icon_button(&icons::MIC, "Dictate", "dictate", t)
                .help(format!("Dictate ({shortcut})"))
                .on_press_tx(toggle),
        ),
        Dictation::Recording { secs, .. } => (
            Some(
                status("dictation-timer")
                    .child(super::dot(t.accent, 7.0).looping(super::RECORDING.spec()))
                    .child(
                        text(dictation::clock_label(*secs))
                            .font(ty::SMALL.features("'tnum' 1"))
                            .color(t.text),
                    )
                    .child(cancel),
            ),
            button
                .label("Stop and transcribe")
                .help(format!("Stop and transcribe ({shortcut})"))
                .fill(t.accent)
                .hover_fill(t.accent_hover)
                .cursor(Cursor::Pointer)
                .looping(super::MIC.spec())
                .child(icon(&icons::MIC, 17.0).color(t.on_accent))
                .on_press_tx(toggle),
        ),
        Dictation::Transcribing { send_to, .. } => (
            Some(
                status("dictation-busy")
                    .children((0..3).map(|i| {
                        super::dot(t.text3, 5.0).looping(super::WAITING.delayed(i as f32 * 0.2))
                    }))
                    .child(
                        text(if send_to.is_some() {
                            "Transcribing, then sending\u{2026}"
                        } else {
                            "Transcribing\u{2026}"
                        })
                        .font(ty::SMALL)
                        .color(t.text_secondary),
                    )
                    .child(cancel),
            ),
            button
                .label("Transcribing")
                .child(icon(&icons::MIC, 17.0).color(t.text3)),
        ),
    };
    Some(row().gap(4.0).center_y().children(status).child(button))
}

/// While recording, the hint line says how to finish.
#[cfg(not(target_arch = "wasm32"))]
fn recording_hint(s: &State) -> Option<String> {
    matches!(s.dictation, crate::dictation::Dictation::Recording { .. }).then(|| {
        format!(
            "Recording \u{00b7} the mic or {} to transcribe \u{00b7} Enter to send \u{00b7} Esc to cancel",
            crate::dictation::SHORTCUT.label()
        )
    })
}

/// No recorder on the web build (the browser client records itself).
#[cfg(target_arch = "wasm32")]
fn mic(_s: &State, _t: &th::Theme) -> Option<El> {
    None
}

#[cfg(target_arch = "wasm32")]
fn recording_hint(_s: &State) -> Option<String> {
    None
}

/// Ultracode on or off: Claude Code's multi-agent workflow mode, for the
/// thread's next turns or for the new session. On a phone only its icon.
fn ultracode_pill(on: bool, help: &str, narrow: bool, t: &th::Theme) -> El {
    th::toggle_pill("Ultracode", !narrow, &icons::AGENTS, on, "ultracode", t)
        .help(help)
        .on_press(|s: &mut State| s.toggle_ultracode())
}

/// The model, effort and permissions panel: one row per family with its
/// versions, the effort levels, then the agent's permission modes. Applies
/// to `focus`'s next turns (branches started from it inherit it), or to
/// the new session being written.
/// How much of `backend`'s quota is used ("5h 2% · week 17%"), with
/// the reset times on hover; red from 90%. None when the daemon doesn't
/// know.
fn usage_line(s: &State, backend: &str, dark: bool) -> Option<El> {
    let t = th::theme(dark);
    let u = view::usage_summary(&s.model, backend, super::overlays::now_ms())?;
    Some(
        text(u.line)
            .font(ty::SMALL)
            .color(if u.max_used >= 90.0 {
                t.danger
            } else {
                t.text3
            })
            .wrap()
            .help(u.detail),
    )
}

/// The agent pill's list, the current one marked: the agents a new
/// session can run on (picking one switches the session being composed),
/// or those `thread`'s next message can go to.
fn agent_menu(
    s: &State,
    thread: Option<&str>,
    choices: &[&'static str],
    current: &str,
    dark: bool,
) -> El {
    let t = th::theme(dark);
    let mut list = col()
        .key("agent-menu")
        .w_full()
        .gap(2.0)
        .padding(8.0)
        .radius(12.0)
        .fill(t.raised)
        .child(
            text("Agent")
                .font(ty::UI_STRONG)
                .color(t.text)
                .padding(4.0)
                .px(8.0),
        );
    for &b in choices {
        let on = b == current;
        let mut item = row()
            .w_full()
            .gap(8.0)
            .padding(7.0)
            .px(8.0)
            .radius(8.0)
            .center_y()
            .cursor(rune::Cursor::Pointer)
            .role("button")
            .label(backends::label(b))
            .key(format!("agent-{b}"))
            .hover_fill(t.hover);
        let mut name = col()
            .gap(2.0)
            .grow(1.0)
            .min_w(0.0)
            .child(text(backends::label(b)).font(ty::UI).color(t.text));
        if let Some(u) = usage_line(s, b, dark) {
            name = name.child(u);
        }
        item = item.child(name).on_press({
            let thread = thread.map(str::to_string);
            move |s: &mut State| match &thread {
                Some(id) => s.pick_switch(id, b),
                None => s.set_new_backend(b),
            }
        });
        if on {
            item = item
                .fill(t.accent_soft())
                .child(icon(&icons::CHECK, 14.0).color(t.accent));
        }
        list = list.child(item);
    }
    list
}

#[allow(clippy::too_many_arguments)]
fn model_menu(
    s: &State,
    focus: Option<&str>,
    switching: bool,
    branching: bool,
    model: Option<&str>,
    effort: Option<&str>,
    levels: &[(String, String)],
    permission: Option<&str>,
    backend: &str,
    cap: f32,
    dark: bool,
) -> El {
    let t = th::theme(dark);
    let set_model = |value: Option<String>| {
        let id = focus.map(str::to_string);
        move |s: &mut State| {
            let model = value.clone();
            match &id {
                Some(thread) => {
                    s.send(ClientMsg::SetModel {
                        thread: thread.clone(),
                        model,
                    });
                }
                None if switching => {
                    if let Some(sw) = s.switch_to.as_mut() {
                        sw.model = Some(model.unwrap_or_default());
                    }
                }
                None => s.new_model = Some(model.unwrap_or_default()),
            }
        }
    };
    let set_effort = |value: Option<String>| {
        let id = focus.map(str::to_string);
        move |s: &mut State| {
            let effort = value.clone();
            match &id {
                Some(thread) => {
                    s.send(ClientMsg::SetEffort {
                        thread: thread.clone(),
                        effort,
                    });
                }
                None if switching => {
                    if let Some(sw) = s.switch_to.as_mut() {
                        sw.effort = Some(effort.unwrap_or_default());
                    }
                }
                None => s.new_effort = Some(effort.unwrap_or_default()),
            }
        }
    };
    let set_permission = |value: String| {
        let id = focus.map(str::to_string);
        move |s: &mut State| match &id {
            Some(thread) => {
                s.send(ClientMsg::SetPermissionMode {
                    thread: thread.clone(),
                    mode: Some(value.clone()),
                });
            }
            None if switching => {
                if let Some(sw) = s.switch_to.as_mut() {
                    sw.permission = Some(value.clone());
                }
            }
            None => s.new_permission = Some(value.clone()),
        }
    };
    let panel = col()
        .key("model-menu")
        .w_full()
        .gap(8.0)
        .padding(12.0)
        .radius(12.0)
        .fill(t.raised)
        .child(
            row()
                .w_full()
                .center_y()
                .child(text("Model").font(ty::UI_STRONG).color(t.text).grow(1.0))
                .child(
                    th::ghost("Done", None, "model-done", &t)
                        .on_press(|s: &mut State| s.model_menu = false),
                ),
        );
    // What the agent's quota has left, as models and effort spend it.
    let panel = match usage_line(s, backend, dark) {
        Some(u) => panel.child(u),
        None => panel,
    };
    // Taller than `cap` (a small window), the choices scroll under the
    // header.
    let mut body = col()
        .key("model-menu-body")
        .w_full()
        .gap(8.0)
        .max_h(cap)
        .scroll(ScrollSpec::default())
        .children(model_rows(
            s, model, "model-", dark, backend, true, set_model,
        ))
        .child(el().h(1.0).w_full().fill(t.separator));
    // An OpenCode model without variants has no levels.
    if !levels.is_empty() {
        body = body
            .child(effort_row(
                Some("Effort"),
                effort,
                "effort-",
                dark,
                levels,
                set_effort,
            ))
            .child(el().h(1.0).w_full().fill(t.separator));
    }
    let body = body
        .children(permission_rows(
            permission,
            "permission-",
            dark,
            backend,
            set_permission,
        ))
        .child(
            text(if switching {
                if branching {
                    "For this branch on the new agent; the parent thread stays as it is. Permissions decide what the agent may do without asking you."
                } else {
                    "For the new session on this agent. Permissions decide what the agent may do without asking you."
                }
            } else if levels.is_empty() {
                "Takes effect from the next turn; branches started here inherit it. Permissions decide what the agent may do without asking you."
            } else {
                "Takes effect from the next turn; branches started here inherit it. Higher effort thinks longer and uses more of your usage. Permissions decide what the agent may do without asking you."
            })
                .font(ty::SMALL)
                .color(t.text3)
                .wrap(),
        );
    panel.child(body)
}
