//! Right bar (SPEC §6.6): one card per child of the focused thread, in
//! document order. The cards column moves with the conversation's scroll
//! (a live offset set from the conversation's `on_scroll_offset`), so the
//! cards of the highlights nearest the viewport's middle sit mid-bar.

use super::theme::{self as th, ty};
use burrow_client::view::{self, HighlightKind};
use rune::{Cursor, Cx, El, Tx, col, el, row, text};

use super::{RIGHT_W, menu, style_color};
use crate::State;

pub fn bar(s: &State, cx: &mut Cx<State>, dark: bool) -> El {
    let t = th::theme(dark);
    let _ = cx;
    let mut cards = col()
        .key("right-cards")
        .w_full()
        .gap(10.0)
        .padding(12.0)
        .live_offset(&s.bar_offset);
    let list = s
        .focused()
        .map(|f| view::right_bar_cards(&s.model, f))
        .unwrap_or_default();
    if list.is_empty() && s.focused().is_some() {
        cards = cards.child(
            text("Select any passage to branch from it, or use \u{2442}\u{00a0}Branch\u{00a0}from\u{00a0}here to continue in a new direction while keeping this thread as it is.")
                .font(ty::SMALL)
                .color(t.text3)
                .wrap(),
        );
    }
    for card in list {
        let color = style_color(&card.style, dark);
        let id = card.child_id.clone();
        let state_label = match card.style.kind {
            HighlightKind::Running => "running",
            HighlightKind::NeedsInput => "needs input",
            HighlightKind::Error => "error",
            HighlightKind::Done if card.style.dot => "new",
            HighlightKind::Done => "",
            HighlightKind::Archived => "archived",
        };
        let mut meta = row().gap(6.0).center_y();
        if card.checkpoint {
            meta = meta.child(
                text("\u{2442} checkpoint")
                    .font(ty::SMALL)
                    .color(t.text_secondary),
            );
        }
        if let Some(b) = &card.backend {
            meta = meta.child(
                text(burrow_protocol::backends::short_label(b))
                    .font(ty::SMALL)
                    .color(t.text_secondary),
            );
        }
        let marks = match (card.marked, card.concluded) {
            (true, Some(false)) => "marked \u{00b7} concluded",
            (true, Some(true)) => "marked \u{00b7} went on after its conclusion",
            (true, None) => "marked",
            (false, Some(false)) => "concluded",
            (false, Some(true)) => "went on after its conclusion",
            (false, None) => "",
        };
        if !marks.is_empty() {
            meta = meta.child(text(marks).font(ty::SMALL).color(t.text_secondary));
        }
        if !state_label.is_empty() {
            meta = meta.child(text(state_label).font(ty::SMALL).color(if card.style.dot {
                color
            } else {
                t.text_secondary
            }));
        }
        if card.style.below.any() {
            meta = meta.child(
                row()
                    .gap(4.0)
                    .center_y()
                    .child(super::conv::below_mark(card.style.below, &t))
                    .child(
                        text(card.style.below.label())
                            .font(ty::SMALL)
                            .color(t.text_secondary),
                    ),
            );
        }
        let mut body = col()
            .gap(4.0)
            .grow(1.0)
            .min_w(0.0)
            .child(
                text(card.question.clone())
                    .font(ty::UI)
                    .color(t.text)
                    .wrap(),
            )
            .child(meta);
        if let Some(a) = &card.answer_line {
            body = body.child(
                text(a.clone())
                    .font(ty::SMALL)
                    .color(t.text_secondary)
                    .truncate(),
            );
        }
        // Decoration, like a dot: a running card's bar pulses on its own.
        let mut bar = el().w(3.0).h(34.0).radius(1.5).fill(color).a11y_hidden();
        if card.style.kind == HighlightKind::Running {
            bar = bar.looping(super::CARD.spec());
        }
        let card_id = card.child_id.clone();
        cards = cards.child(menu::on_thread(
            row()
                .key(format!("card-{}", card.child_id))
                .w_full()
                .gap(8.0)
                .padding(10.0)
                .radius(12.0)
                // A soft wash of the thread's colour (grey while it runs).
                .fill(color.alpha(if dark { 0.13 } else { 0.10 }))
                .border(1.0, color.alpha(0.32))
                .hover_fill(color.alpha(if dark { 0.22 } else { 0.18 }))
                .cursor(Cursor::Pointer)
                .child(bar)
                .child(body)
                .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open_child(&id, tx)),
            &card_id,
        ));
    }
    col()
        .key("right-bar")
        .w(RIGHT_W)
        .h_full()
        .min_h(0.0)
        .fill(t.app)
        .border_sides([0.0, 0.0, 0.0, 1.0], t.separator)
        .clip_rounded(0.0)
        .child(cards)
}
