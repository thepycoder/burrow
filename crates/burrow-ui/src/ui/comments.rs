//! Comments in the view (see `crate::comments`): the marker-pen highlight
//! on a commented passage, its badge in the margin, the popover where the
//! remark is written, and the composer's pills.

use burrow_client::view;
use rune::{Color, Cursor, Cx, El, KeyEvent, Tx, col, el, icon, row, text, text_input};
use rune_kit::markdown::Highlight;

use super::icons;
use super::theme::{self as th, ty};
use crate::State;
use crate::comments::{Comment, comment_key};

/// The comments' colour: the grey of a branch still on its first turn
/// (before it gets its colour), ringed in the text colour (white in the
/// dark theme) so it stands apart from the branches.
fn first_turn() -> view::HighlightStyle {
    view::HighlightStyle {
        kind: view::HighlightKind::Running,
        color: None,
        dot: false,
        below: view::Below::default(),
    }
}

pub fn ink(dark: bool) -> Color {
    super::rgb(first_turn().paint(dark).fill)
}

/// A comment's highlight in its message: that grey wash (steady, no
/// pulse) with a thin ring, both stronger while its popover is open.
pub fn highlight(id: u64, open: bool, dark: bool) -> Highlight {
    let t = th::theme(dark);
    let p = first_turn().paint(dark);
    let fill = super::rgb(p.fill).alpha(if open { 0x60 } else { p.fill_alpha } as f32 / 255.0);
    Highlight::new()
        .bg(fill)
        .ring(
            t.text.alpha(if open { 0.95 } else { 0.7 }),
            if open { 1.5 } else { 1.0 },
        )
        .key(comment_key(id))
}

/// What a comment's badge and pill say on hover.
fn summary(c: &Comment) -> String {
    let quote = view::one_line(&c.quote, 140);
    if c.remark.is_empty() {
        format!("\u{201c}{quote}\u{201d}")
    } else {
        format!("\u{201c}{quote}\u{201d}\n{}", c.remark)
    }
}

/// Badges in the margin beside `thread`'s commented passages, at their
/// first line, positioned in the conversation column `c` (its layout).
/// Hovering one shows the remark; clicking opens it.
pub fn badges(s: &State, cx: &mut Cx<State>, thread: &str, c: [f32; 4], dark: bool) -> Vec<El> {
    let t = th::theme(dark);
    let mut out = Vec::new();
    for cm in &s.comments {
        if cm.at.as_ref().is_none_or(|a| a.thread != thread) {
            continue;
        }
        let Some(r) = cx.layout(&comment_key(cm.id)) else {
            continue;
        };
        let open = s.comment_edit.as_ref().is_some_and(|e| e.id == cm.id);
        let size = 18.0;
        let x = c[2] - size - 1.0;
        let y = r[1] - c[1] + 1.0;
        let id = cm.id;
        out.push(
            el().key(format!("comment-badge-{}", cm.id))
                .absolute(x, y)
                .size(size, size)
                .radius(size / 2.0)
                .center()
                .fill(if open {
                    ink(dark)
                } else {
                    ink(dark).alpha(0.22)
                })
                .hover_fill(ink(dark).alpha(0.5))
                .cursor(Cursor::Pointer)
                .role("button")
                .label("Open the comment")
                .help(summary(cm))
                .child(icon(&icons::COMMENT, 12.0).color(if open { t.bg } else { t.text }))
                .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open_comment(id, tx)),
        );
    }
    out
}

const POPOVER_W: f32 = 340.0;

/// The open comment's popover in `thread`'s conversation column (layout
/// `c`), under its passage (above it near the end), so it scrolls with
/// the text.
pub fn anchored(
    s: &State,
    cx: &mut Cx<State>,
    thread: &str,
    c: [f32; 4],
    dark: bool,
) -> Option<El> {
    let e = s.comment_edit.as_ref()?;
    let cm = s.comments.iter().find(|x| x.id == e.id)?;
    if cm.at.as_ref()?.thread != thread {
        return None;
    }
    let r = cx.layout(&comment_key(cm.id))?;
    let h = cx
        .layout_size("comment-popover")
        .map(|s| s[1])
        .unwrap_or(150.0);
    let w = POPOVER_W.min(c[2] - 16.0);
    let x = (r[0] - c[0]).clamp(8.0, (c[2] - w - 8.0).max(8.0));
    let below = r[1] + r[3] - c[1] + 6.0;
    let y = if below + h > c[3] {
        (r[1] - c[1] - h - 6.0).max(0.0)
    } else {
        below
    };
    Some(body(s, e, cm, dark).absolute(x, y).w(w))
}

/// The open comment's popover over the window, above the composer: for a
/// comment whose passage isn't marked (or not on screen).
pub fn popover(s: &State, cx: &mut Cx<State>, dark: bool) -> Option<El> {
    let e = s.comment_edit.as_ref()?;
    let c = s.comments.iter().find(|c| c.id == e.id)?;
    if c.at.is_some() && cx.layout(&comment_key(c.id)).is_some() {
        return None;
    }
    let win = cx.layout("root").unwrap_or([0.0, 0.0, 1280.0, 800.0]);
    let h = cx
        .layout_size("comment-popover")
        .map(|s| s[1])
        .unwrap_or(150.0);
    let w = POPOVER_W.min(win[2] - 8.0);
    let (x, y) = match cx.layout("composer-card") {
        Some(r) => (r[0] + 12.0, r[1] - h - 8.0),
        None => ((win[2] - w) / 2.0, win[3] / 2.0),
    };
    let x = x.clamp(4.0, (win[2] - w - 4.0).max(4.0));
    let y = y.clamp(4.0, (win[3] - h - 4.0).max(4.0));
    Some(body(s, e, c, dark).absolute(x, y).w(w))
}

/// The popover itself: the passage, the remark being written, and
/// Remove / Cancel / Done.
fn body(s: &State, e: &crate::comments::CommentEdit, c: &Comment, dark: bool) -> El {
    let t = th::theme(dark);
    let id = c.id;
    let quote = row()
        .gap(8.0)
        .child(el().w(3.0).radius(1.5).fill(ink(dark)).h_full())
        .child(
            text(view::one_line(&c.quote, 220))
                .font(ty::SMALL)
                .color(t.text_secondary)
                .wrap()
                .max_lines(3)
                .grow(1.0)
                .min_w(0.0),
        );
    let input = text_input(&e.text, ty::INPUT)
        .key("comment-input")
        .label("Comment")
        .placeholder("Add a remark\u{2026}", t.text3)
        .w_full()
        .padding(7.0)
        .px(9.0)
        .radius(8.0)
        .fill(t.raised)
        .on_edit(|s: &mut State| &mut s.comment_edit.as_mut().expect("comment open").text)
        .on_submit(|s: &mut State, tx: &mut Tx| s.comment_done(tx));
    let mut controls = row().w_full().gap(4.0).center_y().child(
        th::ghost("Remove", None, "comment-remove", &t)
            .on_press(move |s: &mut State| s.remove_comment(id)),
    );
    controls = controls.child(el().grow(1.0));
    #[cfg(not(target_arch = "wasm32"))]
    if s.can_dictate() {
        let recording = !matches!(s.dictation, crate::dictation::Dictation::Idle);
        let mic = th::icon_button(&icons::MIC, "Dictate the remark", "comment-mic", &t);
        controls = controls.child(
            if recording {
                mic.fill(ink(dark).alpha(0.35))
            } else {
                mic
            }
            .on_press_tx(|s: &mut State, tx: &mut Tx| s.toggle_dictation(tx)),
        );
    }
    controls = controls
        .child(
            th::ghost("Cancel", None, "comment-cancel", &t)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.comment_cancel(tx)),
        )
        .child(
            th::primary("Done", None, "comment-done", &t)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.comment_done(tx)),
        );
    col()
        .key("comment-popover")
        .gap(8.0)
        .padding(10.0)
        .radius(12.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(6.0, 18.0, t.shadow)
        .child(quote)
        .child(input)
        .child(controls)
}

/// The composer's comment pills: the remark (or the passage), × to remove;
/// hovering shows both, clicking opens the comment at its passage.
pub fn pills(s: &State, dark: bool) -> Option<El> {
    if s.comments.is_empty() {
        return None;
    }
    let t = th::theme(dark);
    let mut r = row().key("comment-pills").gap(6.0).flex_wrap();
    for c in &s.comments {
        let id = c.id;
        let open = s.comment_edit.as_ref().is_some_and(|e| e.id == id);
        let label = if c.remark.is_empty() {
            format!("\u{201c}{}\u{201d}", view::words(&c.quote, 6))
        } else {
            view::words(&c.remark, 8)
        };
        r = r.child(
            row()
                .key(format!("comment-pill-{id}"))
                .gap(5.0)
                .padding(3.0)
                .pl(8.0)
                .pr(3.0)
                .radius(999.0)
                .center_y()
                .max_w(320.0)
                .fill(ink(dark).alpha(if open { 0.3 } else { 0.14 }))
                .border(1.0, ink(dark).alpha(0.45))
                .hover_fill(ink(dark).alpha(0.3))
                .cursor(Cursor::Pointer)
                .role("button")
                .label(format!("Comment: {label}"))
                .help(summary(c))
                .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open_comment(id, tx))
                .child(icon(&icons::COMMENT, 12.0).color(t.text_secondary))
                .child(
                    text(label)
                        .font(ty::SMALL)
                        .color(t.text)
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                )
                .child(
                    el().key(format!("comment-pill-remove-{id}"))
                        .size(18.0, 18.0)
                        .radius(9.0)
                        .center()
                        .hover_fill(t.hover)
                        .cursor(Cursor::Pointer)
                        .role("button")
                        .label("Remove comment")
                        .child(icon(&icons::CLOSE, 11.0).color(t.text_secondary))
                        .on_press(move |s: &mut State| s.remove_comment(id)),
                ),
        );
    }
    Some(r)
}

/// Escape closes the comment popover (Cancel). For the root's key preview,
/// after dictation's (whose Escape stops a recording first).
pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == rune::Key::Escape && s.comment_edit.is_some() {
        s.comment_cancel(tx);
        return true;
    }
    false
}
