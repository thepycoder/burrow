//! The composer: identical in every thread (SPEC §6.2 step 3), whether it
//! sends a message, a branch's first question, a checkpoint branch's first
//! message or a new session's first prompt.

use burrow_client::view;
use burrow_protocol::ClientMsg;
use rune::tok::{self, type_};
use rune::{El, Tx, col, el, row, text, text_input};

use super::{button, link};
use crate::{PendingBranch, State};

pub fn composer(s: &State, focus: Option<&str>, dark: bool) -> El {
    let t = tok::theme(dark);
    let mut c = col().key("composer").w_full().gap(6.0).padding(12.0);
    let banner = |label: String| {
        row()
            .gap(8.0)
            .center_y()
            .child(
                text(label)
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(link("Cancel", "branch-cancel", dark).on_press(|s: &mut State| s.branch = None))
    };
    match &s.branch {
        Some(PendingBranch::Passage(sel)) => {
            c = c.child(banner(format!(
                "Branch from \u{201c}{}\u{201d}",
                view::words(&sel.quote, 12)
            )))
        }
        Some(PendingBranch::Checkpoint { .. }) => {
            c = c.child(banner(
                "\u{2442} New branch from the end of this conversation \u{2014} this thread stays as it is"
                    .into(),
            ))
        }
        None => {}
    }
    if let Some(f) = focus {
        for (i, chip) in s.model.chips.get(f).into_iter().flatten().enumerate() {
            let body = chip.to_text();
            let color = super::swatch_rgb(chip.color.as_deref(), dark).unwrap_or(t.separator);
            let parent = f.to_string();
            c = c.child(
                row()
                    .key(format!("chip-{i}"))
                    .gap(8.0)
                    .padding(6.0)
                    .radius(6.0)
                    .fill(t.card)
                    .center_y()
                    .child(el().w(3.0).h(18.0).radius(1.5).fill(color))
                    .child(
                        text(view::words(&body, 24))
                            .font(type_::LABEL)
                            .color(t.text)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(link("Insert", format!("chip-insert-{i}"), dark).on_press(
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
                    )),
            );
        }
    }
    if let Some(h) = s.selection_hint {
        c = c.child(text(h).font(type_::MONO_CAPTION).color(t.text_secondary));
    }
    let busy = focus
        .and_then(|f| s.model.thread(f))
        .is_some_and(|t| t.state.is_busy());
    let placeholder = match (&s.branch, &s.new_root, busy) {
        (Some(_), _, _) => "Ask about this\u{2026}",
        (None, Some(_), _) => "What should Claude do?",
        (None, None, true) => "Message (sent when the current turn ends)",
        (None, None, false) => "Message",
    };
    let input = text_input(&s.composer, type_::BODY)
        .key("composer-input")
        .label("Message")
        .placeholder(placeholder, t.text_secondary)
        .w_full()
        .on_edit(|s: &mut State| &mut s.composer)
        .on_submit(|s: &mut State, tx: &mut Tx| s.submit(tx));
    let mut controls = row().gap(8.0).center_y().child(
        text("Enter to send \u{00b7} Shift+Enter for a new line")
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary)
            .truncate()
            .shrink()
            .min_w(0.0),
    );
    controls = controls.child(el().grow(1.0));
    if let Some(f) = focus {
        let has_messages = s
            .model
            .transcript(f)
            .is_some_and(|t| !t.messages.is_empty());
        if s.branch.is_none() && has_messages {
            controls = controls.child(
                link("\u{2442} Branch from here", "checkpoint", dark)
                    .on_press_tx(|s: &mut State, tx: &mut Tx| s.start_checkpoint(tx)),
            );
        }
        if busy {
            let id = f.to_string();
            controls = controls.child(button("Interrupt", "interrupt", dark).on_press(
                move |s: &mut State| {
                    s.send(ClientMsg::Interrupt { thread: id.clone() });
                },
            ));
        }
    }
    controls = controls
        .child(button("Send", "send", dark).on_press_tx(|s: &mut State, tx: &mut Tx| s.submit(tx)));
    c.child(
        el().padding(8.0)
            .radius(8.0)
            .border(1.0, t.card_border)
            .child(input),
    )
    .child(controls)
}
