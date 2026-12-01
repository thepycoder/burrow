//! The composer: identical in every thread (SPEC §6.2 step 3), whether it
//! sends a message, a branch's first question, a checkpoint branch's first
//! message or a new session's first prompt. A rounded card: the input on
//! top, then attach, the model picker, Branch from here, Stop and Send.

use burrow_client::view;
use burrow_protocol::{ClientMsg, settings};
use rune::{Cursor, El, Tx, col, el, icon, row, text, text_input};

use super::theme::{self as th, ty};
use super::{choice, icons, swatch_rgb};
use crate::{PendingBranch, State};

/// Models offered by the picker: (value, label). `""` is Claude Code's default.
const MODELS: &[(&str, &str)] = &[
    ("", "Default model"),
    ("opus", "Opus"),
    ("sonnet", "Sonnet"),
    ("haiku", "Haiku"),
];

fn model_label(m: Option<&str>) -> String {
    let m = m.unwrap_or("");
    MODELS
        .iter()
        .find(|(v, _)| *v == m)
        .map(|(_, l)| l.to_string())
        .unwrap_or_else(|| m.to_string())
}

pub fn composer(s: &State, focus: Option<&str>, dark: bool) -> El {
    let t = th::theme(dark);
    let mut card = col()
        .key("composer-card")
        .w_full()
        .max_w(820.0)
        .gap(8.0)
        .padding(10.0)
        .px(12.0)
        .radius(18.0)
        .fill(t.card)
        .border(1.0, t.card_border);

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
                th::ghost("Cancel", None, "branch-cancel", &t)
                    .on_press(|s: &mut State| s.branch = None),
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
        Some(PendingBranch::Checkpoint { .. }) => {
            card = card.child(banner(
                &icons::BRANCH,
                "New branch from the end of this conversation \u{2014} this thread stays as it is"
                    .into(),
            ))
        }
        None => {}
    }

    // Bring-back summaries waiting to be inserted (SPEC §6.8).
    if let Some(f) = focus {
        for (i, chip) in s.model.chips.get(f).into_iter().flatten().enumerate() {
            let body = chip.to_text();
            let color = swatch_rgb(chip.color.as_deref(), dark).unwrap_or(t.separator);
            let parent = f.to_string();
            card = card.child(
                row()
                    .key(format!("chip-{i}"))
                    .gap(8.0)
                    .padding(7.0)
                    .px(10.0)
                    .radius(10.0)
                    .fill(t.raised)
                    .center_y()
                    .child(el().w(3.0).h(18.0).radius(1.5).fill(color))
                    .child(
                        text(view::words(&body, 24))
                            .font(ty::UI)
                            .color(t.text)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(
                        th::ghost("Insert", None, format!("chip-insert-{i}"), &t).on_press(
                            move |s: &mut State| {
                                // The summary goes into the composer, editable; nothing is sent.
                                let mut txt = s.composer.text.clone();
                                if !txt.is_empty() {
                                    txt.push_str("\n\n");
                                }
                                txt.push_str(&body);
                                s.composer = rune::TextEdit::new(txt);
                                if let Some(v) = s.model.chips.get_mut(&parent)
                                    && i < v.len()
                                {
                                    v.remove(i);
                                }
                            },
                        ),
                    ),
            );
        }
    }

    // Attached files, as removable chips.
    if !s.attachments.is_empty() {
        let mut files = row().gap(6.0).flex_wrap();
        for (i, path) in s.attachments.iter().enumerate() {
            let name = view::folder_name(path);
            files = files.child(
                row()
                    .key(format!("attachment-{i}"))
                    .gap(5.0)
                    .padding(4.0)
                    .px(8.0)
                    .radius(8.0)
                    .center_y()
                    .fill(t.raised)
                    .child(icon(&icons::FILE, 13.0).color(t.text_secondary))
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
    let placeholder = match (&s.branch, &s.new_root, busy) {
        (Some(_), _, _) => "Ask about this\u{2026}",
        (None, Some(_), _) => "What should Claude work on?",
        (None, None, true) => "Reply\u{2026} (sent when the current turn ends)",
        (None, None, false) => "Reply\u{2026}",
    };
    card = card.child(
        text_input(&s.composer, ty::INPUT)
            .key("composer-input")
            .label("Message")
            .placeholder(placeholder, t.text3)
            .w_full()
            .padding(4.0)
            .px(4.0)
            .on_edit(|s: &mut State| &mut s.composer)
            .on_submit(|s: &mut State, tx: &mut Tx| s.submit(tx)),
    );

    // Model picker: the thread's model, or for a new session the default.
    let current = match (focus, thread) {
        (_, Some(th_)) => th_.model.clone(),
        (None, None) => s
            .new_model
            .clone()
            .or_else(|| Some(s.model.setting(settings::DEFAULT_MODEL).to_string())),
        _ => None,
    };
    if s.model_menu {
        let mut opts = row().gap(6.0).flex_wrap().child(
            text("Model for the next turns:")
                .font(ty::SMALL)
                .color(t.text3)
                .padding(6.0),
        );
        for (value, label) in MODELS {
            let on = current.as_deref().unwrap_or("") == *value;
            let (v, id) = (value.to_string(), focus.map(str::to_string));
            opts = opts.child(choice(label, format!("model-{label}"), on, dark).on_press(
                move |s: &mut State| {
                    let model = (!v.is_empty()).then(|| v.clone());
                    match &id {
                        Some(thread) => {
                            s.send(ClientMsg::SetModel {
                                thread: thread.clone(),
                                model,
                            });
                        }
                        None => s.new_model = Some(v.clone()),
                    }
                    s.model_menu = false;
                },
            ));
        }
        card = card.child(opts);
    }

    let mut controls = row().w_full().gap(4.0).center_y();
    #[cfg(not(target_arch = "wasm32"))]
    {
        controls = controls.child(
            th::icon_button(&icons::PAPERCLIP, "Attach files", "attach", &t).on_press_tx(
                |_s: &mut State, tx: &mut Tx| {
                    let options = rune::FileDialogOptions {
                        title: "Attach files".into(),
                        ..Default::default()
                    };
                    tx.open_files(options, |s: &mut State, result, _tx: &mut Tx| {
                        if let Ok(Some(paths)) = result {
                            for p in paths {
                                let p = p.display().to_string();
                                if !s.attachments.contains(&p) {
                                    s.attachments.push(p);
                                }
                            }
                        }
                    });
                },
            ),
        );
    }
    controls = controls.child(
        th::pill(
            &model_label(current.as_deref()),
            Some(&icons::SPARK),
            "model",
            &t,
        )
        .on_press(|s: &mut State| s.model_menu = !s.model_menu),
    );
    controls = controls.child(el().grow(1.0));
    if let Some(f) = focus {
        let has_messages = s
            .model
            .transcript(f)
            .is_some_and(|t| !t.messages.is_empty());
        if s.branch.is_none() && has_messages {
            controls = controls.child(
                th::ghost("Branch from here", Some(&icons::BRANCH), "checkpoint", &t)
                    .on_press_tx(|s: &mut State, tx: &mut Tx| s.start_checkpoint(tx)),
            );
        }
        if busy {
            let id = f.to_string();
            controls = controls.child(
                th::secondary("Stop", Some(&icons::STOP), "interrupt", &t).on_press(
                    move |s: &mut State| {
                        s.send(ClientMsg::Interrupt { thread: id.clone() });
                    },
                ),
            );
        }
    }
    let can_send = !s.composer.text.trim().is_empty() || !s.attachments.is_empty();
    let mut send = th::send_button(can_send, &t);
    if can_send {
        send = send.on_press_tx(|s: &mut State, tx: &mut Tx| s.submit(tx));
    }
    controls = controls.child(send);
    card = card.child(controls);

    // Centred under the conversation, with a quiet hint below.
    col()
        .key("composer")
        .w_full()
        .gap(6.0)
        .padding(12.0)
        .px(16.0)
        .items_center()
        .child(card)
        .child(
            text("Enter to send \u{00b7} Shift+Enter for a new line \u{00b7} select any text to branch from it")
                .font(ty::SMALL)
                .color(t.text3),
        )
}
