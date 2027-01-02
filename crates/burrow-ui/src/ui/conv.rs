//! One conversation pane: the focused thread, or its parent on the left in
//! the split layout. Highlights (SPEC §6.3) are painted from the stored
//! source offsets; clicking one opens its thread. Checkpoint branches show
//! as a branch-point row after the turn they were forked from.

use std::collections::HashMap;

use super::theme::{self as th, ty};
use burrow_client::locate;
use burrow_client::selection::{self, SelectionError};
use burrow_client::view::{self, HighlightKind};
use burrow_protocol::file_link::is_local_image;
use burrow_protocol::settings::REPLY_FONT;
use burrow_protocol::{
    ClientMsg, DeltaKind, Message, MessageKind, PermissionRequest, Role, Thread, ThreadState,
    features,
};
use rune::{
    Cursor, Cx, El, ElementInfo, PointerPress, ScrollPos, ScrollSpec, SelectionChange, TextStyle,
    Tx, col, el, icon, row, text, text_input,
};
use rune_kit::markdown::{Highlight, Markdown, MarkdownStyle};
use serde_json::Value;

use super::{dot, icons, link, menu, rgb, thread_color};
use crate::images::Pic;
use crate::{MenuKind, State};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneRole {
    Focused,
    /// The parent, left of a child opened in split layout.
    SplitParent,
    /// A subagent's trace (see `super::trace`): read-only, its steps
    /// unfolded.
    Trace,
}

pub fn highlight_key(child: &str) -> String {
    format!("hl-{child}")
}

pub(crate) fn md_key(uuid: &str) -> String {
    format!("md-{uuid}")
}

pub(crate) fn conv_key(thread: &str) -> String {
    format!("conv-{thread}")
}

/// Per thread, so a parent keeps its scroll position when it moves into the
/// left pane of the split layout.
pub fn scroll_key(thread: &str) -> String {
    format!("scroll-{thread}")
}

fn flashing(s: &State, child: &str) -> bool {
    s.flash.as_ref().is_some_and(|(c, at)| {
        c == child && rune::time::now().duration_since(*at) < std::time::Duration::from_millis(1200)
    })
}

/// Alpha of a running highlight at pulse phase `p` (0..1), around `base`.
fn pulse_alpha(base: f32, p: f32) -> f32 {
    let wave = 0.5 - 0.5 * (std::f32::consts::TAU * p).cos();
    base * (0.45 + 1.1 * wave)
}

pub fn pane(s: &State, cx: &mut Cx<State>, thread: &str, role: PaneRole, dark: bool) -> El {
    let t = th::theme(dark);
    let mut pane = col()
        .key(format!("pane-{}", thread))
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full();
    if role == PaneRole::SplitParent {
        let label = s
            .model
            .thread(thread)
            .map(|t| view::label(t, 6))
            .unwrap_or_default();
        let id = thread.to_string();
        // When the split opens, the conversation below slides down from
        // where it was (often scrolled, so its messages fill the space this
        // row takes) while this row appears in place. Painted over the
        // conversation, on its own background, the row keeps its clicks
        // and stays readable while they overlap.
        pane = pane.child(
            row()
                .w_full()
                .paint_order(1)
                .fill(t.bg)
                .gap(6.0)
                .padding(8.0)
                .center_y()
                .child(
                    text(label)
                        .font(ty::UI)
                        .color(t.text_secondary)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    link("Open", "split-open-parent", dark)
                        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx)),
                )
                .child(link("\u{2715}", "split-close", dark).on_press(State::close_split)),
        );
    }
    let ckey = conv_key(thread);
    // Readable line length: centre the column in wide panes.
    let pad_x = cx
        .layout_with(&scroll_key(thread), |r| {
            ((r[2] - 860.0) / 2.0).max(20.0).round()
        })
        .unwrap_or(20.0);
    let mut conv = col()
        .key(ckey.clone())
        .w_full()
        .gap(14.0)
        .padding(20.0)
        .px(pad_x);
    let th = s.model.thread(thread);
    // A main line (SPEC §6.2d) shows the turns it goes on from above its
    // own, in place of the pinned line.
    let earlier = if role == PaneRole::Focused {
        s.earlier_parts(thread)
    } else {
        Vec::new()
    };
    for e in &earlier {
        conv = push_items(conv, s, &e.thread, role, dark, Some(e));
    }
    // The original line of a thread whose main line is a branch.
    if role == PaneRole::Focused
        && let Some(b) = view::main_branch(&s.model, thread)
    {
        conv = conv.child(original_banner(b, &t, dark));
    }
    // A branch pins what it came from above its own conversation (SPEC §6.2).
    // A thread continued on another agent shows the earlier part instead.
    if earlier.is_empty()
        && let Some(th) = th
        && let Some(a) = th.anchor.as_ref().filter(|a| !a.handover)
    {
        let bar = view::thread_rgb(th, dark).map(rgb).unwrap_or(t.separator);
        let parent_th = s.model.thread(&a.parent_id);
        let pinned = if a.checkpoint {
            let parent = parent_th.map(|p| view::label(p, 8)).unwrap_or_default();
            text(format!(
                "Checkpoint branch \u{2014} continues from the end of {parent}"
            ))
            .font(ty::UI)
            .color(t.text_secondary)
            .wrap()
        } else {
            text(a.quote.clone())
                .font(TextStyle::new(14.5, 400.0).lh(22.0).italic())
                .color(t.text_secondary)
                .wrap()
        };
        let header = match parent_th {
            Some(p) if p.backend != th.backend => format!(
                "Branched from \u{00b7} {}",
                burrow_protocol::backends::short_label(&th.backend)
            ),
            _ => "Branched from".into(),
        };
        let mut pinned_row = row()
            .key("pinned-quote")
            .gap(12.0)
            .padding(12.0)
            .px(14.0)
            .radius(12.0)
            .fill(bar.alpha(0.08))
            .child(el().w(3.0).h_full().radius(1.5).fill(bar))
            .child(
                col()
                    .gap(4.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        row()
                            .gap(6.0)
                            .center_y()
                            .child(icon(&icons::BRANCH, 13.0).color(t.text3))
                            .child(text(header).font(ty::SMALL).color(t.text3)),
                    )
                    .child(pinned),
            );
        // A checkpoint branch can take its parent's place (SPEC §6.2d).
        if a.checkpoint && s.model.has_feature(features::MAIN_BRANCH) {
            let (id, on) = (thread.to_string(), view::is_main(&s.model, thread));
            pinned_row = pinned_row.child(
                link(
                    if on { "Stop being main" } else { "Make main" },
                    "make-main",
                    dark,
                )
                .help(if on {
                    "Give the main line back to the thread above"
                } else {
                    "Open this branch in place of the thread above, with its earlier turns above it"
                })
                .on_press(move |s: &mut State| s.set_main(&id, !on)),
            );
        }
        conv = conv.child(pinned_row);
    }
    let hl = view::highlights(&s.model, thread);
    let checkpoints = view::checkpoints(&s.model, thread);
    let tr = s.model.transcript(thread);
    let serif = s.model.setting(REPLY_FONT) == "serif";
    let reply_md = th::markdown(&t, serif);
    let prompt_md = th::markdown(&t, false);
    let sending_here = s.sending.iter().any(|m| m.thread == thread);
    let error_text = th
        .filter(|x| x.state == ThreadState::Error)
        .and_then(|x| x.error.clone());
    if let Some(tr) = tr {
        conv = push_items(conv, s, thread, role, dark, None);
        for l in &tr.live {
            let body = if l.kind == DeltaKind::Thinking {
                let tail: String = {
                    let flat = view::one_line(&l.text, usize::MAX);
                    let n = flat.chars().count();
                    flat.chars().skip(n.saturating_sub(180)).collect()
                };
                col()
                    .gap(4.0)
                    .child(
                        row()
                            .gap(7.0)
                            .center_y()
                            .child(icon(&icons::SPARK, 15.0).color(t.accent))
                            .child(
                                text("Thinking\u{2026}")
                                    .font(ty::UI)
                                    .color(t.text_secondary)
                                    .looping(super::THINKING.spec()),
                            ),
                    )
                    .child(text(tail).font(ty::SMALL).color(t.text3).wrap().px(22.0))
            } else {
                let mut md = Markdown::new(l.text.clone())
                    .streaming(!l.done)
                    .selectable(true)
                    .on_link_tx(open_link(thread));
                // Its images come once the message is written.
                if l.text.contains("![")
                    && s.model.has_feature(features::LINKED_IMAGES)
                    && let Some(blank) = s.images.blank.clone()
                {
                    md = md.images(move |src| is_local_image(src).then(|| blank.clone()));
                }
                md.render(&reply_md)
            };
            conv = conv.child(body.key(format!("live-{}", l.live_id)));
        }
        for m in s.sending.iter().filter(|m| m.thread == thread) {
            conv = conv.child(sending(s, m, &prompt_md, &t));
        }
        if tr.messages().is_empty() && tr.live.is_empty() && !sending_here {
            let note = if !tr.loaded {
                "Loading\u{2026}"
            } else if th.is_some_and(|t| t.state == ThreadState::Running) {
                "Starting\u{2026}"
            } else {
                "Nothing here yet."
            };
            conv = conv.child(text(note).font(ty::UI).color(t.text3));
        }
    } else {
        conv = conv.child(text("Loading\u{2026}").font(ty::UI).color(t.text3));
    }
    if let Some(kids) = checkpoints.get("") {
        conv = conv.child(checkpoint_row(s, "end", kids, None, dark));
    }
    if let Some(th) = th {
        if let Some(p) = &th.pending {
            conv = conv.child(if p.is_question {
                question_card(s, thread, p, dark)
            } else {
                permission_card(
                    thread,
                    p,
                    &th.backend,
                    s.open_permission.as_deref() == Some(&p.id),
                    dark,
                )
            });
        }
        if let Some(e) = &error_text {
            let resume = th.can_continue().then(|| thread.to_string());
            conv = conv.child(error_block(thread, e, resume, &t));
        }
        if (th.state == ThreadState::Running || sending_here)
            && tr.is_none_or(|t| t.live.is_empty())
        {
            conv = conv.child(row().gap(5.0).padding(4.0).children(
                (0..3).map(|i| dot(t.text3, 6.0).looping(super::WAITING.delayed(i as f32 * 0.2))),
            ));
        }
    }
    // Unread dots at the end of done & unread highlights (SPEC §6.3), and
    // after them a grey cue for what waits further down the branch (§6.7):
    // a ring if something there needs input, else a dot.
    if let Some(c) = cx.layout(&ckey) {
        for spans in hl.values() {
            for h in spans.iter().filter(|h| h.style.dot || h.style.below.any()) {
                let Some(r) = cx.layout(&highlight_key(&h.child_id)) else {
                    continue;
                };
                let (mut x, y) = (r[0] + r[2] - c[0] - 1.0, r[1] - c[1] - 4.0);
                if h.style.dot {
                    conv = conv.child(
                        dot(rgb(h.style.paint(dark).fill), 7.0)
                            .absolute(x, y)
                            .key(format!("dot-{}", h.child_id)),
                    );
                    x += 9.0;
                }
                if h.style.below.any() {
                    conv = conv.child(
                        below_mark(h.style.below, &t)
                            .absolute(x, y)
                            .key(format!("below-{}", h.child_id)),
                    );
                }
            }
        }
    }
    // Badges in the margin beside commented passages.
    if !s.comments.is_empty()
        && let Some(c) = cx.layout(&ckey)
    {
        conv = conv.children(super::comments::badges(s, cx, thread, c, dark));
        // The open one's popover last, over the text.
        conv = conv.children(super::comments::anchored(s, cx, thread, c, dark));
    }
    let mut scroll = col()
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .scroll(ScrollSpec::stick_bottom())
        .key(scroll_key(thread))
        .child(conv);
    if role == PaneRole::Focused {
        scroll = scroll.on_scroll_offset(right_bar_sync(s, cx, thread));
    }
    pane.child(scroll)
}

/// The conversation items of `thread` added to `conv`: all of them, or
/// for `part` the earlier turns of a main line (SPEC §6.2d), up to its fork
/// and with the original line's chip there.
fn push_items(
    mut conv: El,
    s: &State,
    thread: &str,
    role: PaneRole,
    dark: bool,
    part: Option<&view::Earlier>,
) -> El {
    let t = th::theme(dark);
    let Some(tr) = s.model.transcript(thread) else {
        return conv;
    };
    // Still loading: nothing of it yet.
    if part.is_some_and(|e| e.upto.is_none()) {
        return conv;
    }
    let th = s.model.thread(thread);
    let hl = view::highlights(&s.model, thread);
    let checkpoints = view::checkpoints(&s.model, thread);
    // A trace can't be branched from.
    let fork_points = if role == PaneRole::Trace {
        Default::default()
    } else {
        view::reply_fork_points(&s.model, thread)
    };
    // Tool steps name files relative to the session's folder.
    let cwd = th.map(|x| x.cwd.as_str()).unwrap_or("");
    let serif = s.model.setting(REPLY_FONT) == "serif";
    let reply_md = th::markdown(&t, serif);
    let prompt_md = th::markdown(&t, false);
    // The failed turn's notice is shown once, in the error block below.
    let error_text = th
        .filter(|x| x.state == ThreadState::Error)
        .and_then(|x| x.error.clone());
    let revs = tr.message_revs();
    // Questions asked with a reply are answered from the last turn only
    // (not from above a main line).
    let last_turn = tr
        .messages()
        .last()
        .map(|m| m.turn)
        .filter(|_| part.is_none());
    // The checkpoint branches after record `uuid`, where a turn ends: a
    // reply, a notice, or the folded steps of a turn cut short.
    let cp_row = |conv: El, uuid: &str| -> El {
        let Some(kids) = checkpoints.get(uuid) else {
            return conv;
        };
        conv.child(match part.filter(|e| e.after.as_deref() == Some(uuid)) {
            // Where the main line forks: the original line and the other
            // branches, not the one shown below.
            Some(e) => {
                let others: Vec<Thread> =
                    kids.iter().filter(|k| k.id != e.next).cloned().collect();
                let original = original_chip(s, thread, uuid, dark);
                checkpoint_row(s, uuid, &others, Some(original), dark)
            }
            None => checkpoint_row(s, uuid, kids, None, dark),
        })
    };
    for item in s.items(tr).iter() {
        let first = match item {
            view::Item::Message(i) => *i,
            view::Item::Activity(a) => a.messages.start,
        };
        if part.and_then(|e| e.upto).is_some_and(|n| first >= n) {
            break;
        }
        match item {
            view::Item::Activity(a) => {
                // A trace is read for its steps: they start unfolded
                // (the set then holds the folded ones).
                let open = s.open_activity.contains(&a.key) != (role == PaneRole::Trace);
                // An activity is made from the messages it folds alone,
                // so their revisions say when it changes.
                let open_steps: Vec<usize> = s
                    .open_steps
                    .iter()
                    .filter(|(k, _)| *k == a.key)
                    .map(|(_, i)| *i)
                    .collect();
                let version = (open, dark, &open_steps, cwd, &revs[a.messages.clone()]);
                conv = conv.child(rune::memo(
                    format!("act-{thread}-{}", a.key),
                    version,
                    || activity(a, thread, cwd, open, &open_steps, &t),
                ));
                // What its tools showed Claude (screenshots, image
                // files it read) stays in view when it is folded.
                let folded = &tr.messages()[a.messages.clone()];
                if folded.iter().any(|m| !m.images.is_empty()) {
                    let version = (&revs[a.messages.clone()], s.images.generation, dark);
                    conv = conv.child(rune::memo(
                        format!("act-img-{thread}-{}", a.key),
                        version,
                        || tool_images(s, thread, folded, &t),
                    ));
                }
                if let Some(last) = folded.last() {
                    conv = cp_row(conv, &last.uuid);
                }
            }
            view::Item::Message(i) => {
                let m = &tr.messages()[*i];
                if m.kind == MessageKind::Notice
                    && error_text
                        .as_deref()
                        .is_some_and(|e| e.contains(m.markdown.trim()))
                {
                    conv = cp_row(conv, &m.uuid);
                    continue;
                }
                let spans = hl.get(&m.uuid).map(Vec::as_slice).unwrap_or(&[]);
                let md = if m.role == Role::User {
                    &prompt_md
                } else {
                    &reply_md
                };
                let editing = s
                    .editing
                    .as_ref()
                    .is_some_and(|(th_, u)| th_ == thread && *u == m.uuid);
                conv = conv.child(if editing {
                    // The editor follows its field as it is typed in.
                    message(s, thread, m, spans, md, &t)
                } else {
                    // Built again only when something it shows changes.
                    // The version lists everything `message` reads: the
                    // message (its revision), its highlights, which of
                    // them flash, the pulse step if one is running,
                    // whether a prompt is hovered and can be edited, the
                    // theme and the reply font. Its handlers capture
                    // only ids.
                    let user = m.role == Role::User;
                    let version = (
                        revs[*i],
                        spans,
                        spans
                            .iter()
                            .map(|h| flashing(s, &h.child_id))
                            .collect::<Vec<_>>(),
                        spans
                            .iter()
                            .any(|h| h.style.paint(dark).pulse)
                            .then_some(s.pulse.to_bits()),
                        user && s.hover_msg.as_deref() == Some(m.uuid.as_str()),
                        user && view::edit_target(&s.model, thread, &m.uuid).is_some(),
                        // Its thumbnails, as they arrive.
                        (!m.images.is_empty()).then_some(s.images.generation),
                        s.images.linked_version(&m.uuid),
                        dark,
                        serif,
                        s.comments_in(thread, &m.uuid),
                    );
                    // And its equations, as they finish rendering.
                    let key = format!("msg-{thread}-{}", m.uuid);
                    let version = (version, rune_kit::math::version(&key));
                    rune::memo(key.clone(), version, || {
                        rune_kit::math::collect(&key, || message(s, thread, m, spans, md, &t))
                    })
                });
                if !m.questions.is_empty() && Some(m.turn) == last_turn {
                    conv = conv.child(reply_questions(thread, m, &t));
                }
                if fork_points.contains(&m.uuid) {
                    conv = conv.child(reply_actions(thread, &m.uuid, &t));
                }
                conv = cp_row(conv, &m.uuid);
            }
        }
    }
    conv
}

/// The chip of `thread`'s own line from the fork at `after` on, in the
/// branch-point row of its main line: opens the thread itself.
fn original_chip(s: &State, thread: &str, after: &str, dark: bool) -> El {
    let t = th::theme(dark);
    let Some(p) = s.model.thread(thread) else {
        return el();
    };
    let words = view::prompt_after(&s.model, thread, after)
        .map(|q| view::words(&q, 7))
        .unwrap_or_else(|| "nothing after this".into());
    let c = thread_color(p, dark);
    let id = thread.to_string();
    let mut chip = row()
        .key(format!("original-{thread}"))
        .gap(6.0)
        .padding(6.0)
        .radius(12.0)
        .center_y()
        .border(1.0, t.separator)
        .fill(t.raised)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(format!("Open the original line: {words}"))
        .help("The line this thread had before a branch was made main")
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open_exact(&id, tx))
        .child(dot(c, 8.0))
        .child(text("Original").font(ty::SMALL).color(t.text3))
        .child(text(words).font(ty::UI).color(t.text).truncate());
    if p.unread {
        chip = chip.child(dot(c, 6.0));
    }
    chip
}

/// Above a thread whose main line goes on in branch `b` (SPEC §6.2d): this
/// is the original line; opening the thread shows `b`.
fn original_banner(b: &Thread, t: &th::Theme, dark: bool) -> El {
    let (id, open_id) = (b.id.clone(), b.id.clone());
    row()
        .key("original-banner")
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .px(14.0)
        .radius(12.0)
        .fill(t.raised)
        .center_y()
        .child(icon(&icons::BRANCH, 14.0).color(t.text3))
        .child(
            text(format!(
                "The original line. Opening this thread shows the main branch \u{201c}{}\u{201d}.",
                view::words(b.question.as_deref().unwrap_or("branch"), 7)
            ))
            .font(ty::SMALL)
            .color(t.text_secondary)
            .wrap()
            .grow(1.0)
            .min_w(0.0),
        )
        .child(
            link("Open main", "open-main", dark)
                .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open_child(&open_id, tx)),
        )
        .child(
            link("Make this main", "original-main", dark)
                .help("Open this line again when the thread is opened")
                .on_press(move |s: &mut State| s.set_main(&id, false)),
        )
}

/// Keeps the right bar's cards next to their highlights (SPEC §6.6): reads
/// where highlights and cards are laid out (unscrolled, so this doesn't
/// re-run per scroll frame) and maps the conversation's scroll offset onto
/// the bar's live offset.
fn right_bar_sync(s: &State, cx: &mut Cx<State>, thread: &str) -> impl Fn(ScrollPos) + 'static {
    let conv = cx.layout(&conv_key(thread));
    let cards_top = cx.layout("right-cards").map(|r| r[1]);
    let mut hys = Vec::new();
    let mut centers = Vec::new();
    if let (Some(conv), Some(top)) = (conv, cards_top) {
        for card in view::right_bar_cards(&s.model, thread) {
            if let (Some(h), Some(c)) = (
                cx.layout(&highlight_key(&card.child_id)),
                cx.layout(&format!("card-{}", card.child_id)),
            ) {
                let y = h[1] - conv[1] + h[3] / 2.0;
                if hys.last().is_some_and(|l: &f32| *l > y) {
                    continue; // keep it monotonic
                }
                hys.push(y);
                centers.push(c[1] - top + c[3] / 2.0);
            }
        }
    }
    let bar_h = cx.layout_size("right-bar").map(|s| s[1]).unwrap_or(0.0);
    let content_h = cx.layout_size("right-cards").map(|s| s[1]).unwrap_or(0.0);
    let live = s.bar_offset.clone();
    move |pos: ScrollPos| {
        let off = view::right_bar_offset(
            pos.offset[1],
            pos.viewport[1],
            &hys,
            &centers,
            bar_h,
            content_h,
        );
        live.set([0.0, -off]);
    }
}

/// A thread being started (see [`crate::Opening`]): its prompt, as the
/// thread will show it, and the waiting dots.
pub fn opening(s: &State, o: &crate::Opening, dark: bool) -> El {
    let t = th::theme(dark);
    let mut conv = col()
        .key("opening")
        .w_full()
        // 860 of text and the padding, as in `pane`.
        .max_w(900.0)
        .gap(14.0)
        .padding(20.0);
    if let Some(q) = &o.quote {
        conv = conv.child(
            row()
                .gap(8.0)
                .padding(8.0)
                .px(12.0)
                .radius(10.0)
                .fill(t.accent_soft())
                .child(icon(&icons::BRANCH, 15.0).color(t.accent))
                .child(
                    text(view::words(q, 40))
                        .font(ty::UI)
                        .color(t.text_secondary)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    conv = conv
        .child(
            prompt_bubble(
                thumbs(
                    o.attachments
                        .iter()
                        .filter_map(|p| s.images.local(p))
                        .enumerate()
                        .map(|(i, img)| thumb(format!("opening-img-{i}"), Some(img), &t)),
                ),
                &o.prompt,
                |md| md.render(&th::markdown(&t, false)),
                None,
                &t,
            )
            .key("opening-prompt"),
        )
        .child(row().key("opening-wait").gap(5.0).padding(4.0).children(
            (0..3).map(|i| dot(t.text3, 6.0).looping(super::WAITING.delayed(i as f32 * 0.2))),
        ));
    col()
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .items_center()
        .fill(t.bg)
        .child(conv)
}

/// A prompt on its way to the thread (see [`crate::Sending`]), drawn as
/// the thread will draw it once it has it.
fn sending(s: &State, m: &crate::Sending, md: &MarkdownStyle, t: &th::Theme) -> El {
    prompt_bubble(
        thumbs(
            m.attachments
                .iter()
                .filter_map(|p| s.images.local(p))
                .enumerate()
                .map(|(i, img)| thumb(format!("sending-{}-img-{i}", m.req), Some(img), t)),
        ),
        &m.text,
        |text| text.render(md),
        None,
        t,
    )
    .key(format!("sending-{}", m.req))
}

/// A prompt in its soft bubble on the right, like Claude's apps: its
/// images, then its text. The same whether the thread has it already or it
/// is still on its way, so it stays put when the one replaces the other.
///
/// It sits in a row, which settles its width first and its height for that
/// width. As a column's own child (items_end), its height came out for
/// unwrapped text and max_w then narrowed it: a paragraph that wrapped ran
/// out of the bubble.
fn prompt_bubble(
    images: Option<El>,
    markdown: &str,
    render: impl FnOnce(Markdown) -> El,
    referenced: Option<El>,
    t: &th::Theme,
) -> El {
    row().w_full().justify_end().child(
        col()
            .padding(11.0)
            .px(15.0)
            .radius(16.0)
            .fill(t.raised)
            .max_w(620.0)
            .shrink()
            .min_w(0.0)
            .gap(8.0)
            .children(images)
            .children((!markdown.is_empty()).then(|| render(message_markdown(markdown))))
            .children(referenced),
    )
}

/// A message's text. A path or URL longer than the line breaks inside
/// itself, as CSS `overflow-wrap: anywhere`, instead of running out of the
/// bubble or the column (an attachment's upload path).
fn message_markdown(markdown: &str) -> Markdown {
    Markdown::new(markdown.to_string()).wrap_anywhere(true)
}

/// A row of thumbnails, right-aligned like the prompt they belong to;
/// None without any.
fn thumbs(cells: impl Iterator<Item = El>) -> Option<El> {
    let mut cells = cells.peekable();
    cells.peek()?;
    Some(row().gap(6.0).flex_wrap().justify_end().children(cells))
}

/// One thumbnail: the image cropped to a square, or a placeholder while it
/// comes.
fn thumb(key: String, img: Option<&rune::Image>, t: &th::Theme) -> El {
    let cell = el()
        .key(key)
        .size(crate::images::THUMB_PT, crate::images::THUMB_PT)
        .radius(10.0)
        .fill(t.card);
    match img {
        Some(img) => cell.pixels_fit(img.pixels(), rune::SurfaceFit::Fill),
        None => cell,
    }
}

/// A prompt's images (see [`crate::images`]): thumbnails; a click shows
/// one whole.
fn prompt_images(s: &State, thread: &str, m: &Message, t: &th::Theme) -> Option<El> {
    thumbs((0..m.images.len() as u32).map(|i| {
        let key = (thread.to_string(), m.uuid.clone(), Pic::Index(i), false);
        let mut cell = thumb(format!("img-{}-{i}", m.uuid), s.images.get(&key), t)
            .cursor(Cursor::Pointer)
            .role("button")
            .label("Show the image");
        if s.images.failed(&key) {
            cell = cell.border(1.0, t.danger);
        }
        let (thr, uuid) = (thread.to_string(), m.uuid.clone());
        cell.on_press(move |s: &mut State| s.show_image(&thr, &uuid, Pic::Index(i)))
    }))
}

/// The images in a run of tool steps' results, as previews at their own
/// shape, left-aligned like the reply they belong to; a click shows one
/// whole.
fn tool_images(s: &State, thread: &str, messages: &[Message], t: &th::Theme) -> El {
    use crate::images::{PREVIEW_MAX_W, PREVIEW_PT};
    let cells = messages
        .iter()
        .filter(|m| matches!(m.kind, MessageKind::ToolResult { .. }))
        .flat_map(|m| (0..m.images.len() as u32).map(move |i| (m, i)))
        .map(|(m, i)| {
            let key = (thread.to_string(), m.uuid.clone(), Pic::Index(i), false);
            let img = s.images.get(&key);
            // At most PREVIEW_PT high and PREVIEW_MAX_W wide, never
            // enlarged; a box of that height while it comes.
            let (w, h) = match img.and_then(rune::Image::size) {
                Some([w, h]) if w > 0 && h > 0 => {
                    let (w, h) = (w as f32, h as f32);
                    let k = (PREVIEW_PT / h).min(PREVIEW_MAX_W / w).min(1.0);
                    // A tiny one keeps a box big enough to click.
                    ((w * k).max(48.0), (h * k).max(48.0))
                }
                _ => (PREVIEW_PT * 4.0 / 3.0, PREVIEW_PT),
            };
            let mut cell = el()
                .key(format!("timg-{}-{i}", m.uuid))
                .size(w, h)
                .radius(10.0)
                .fill(t.card)
                .border(1.0, t.separator)
                .cursor(Cursor::Pointer)
                .role("button")
                .label("Show the image");
            if let Some(img) = img {
                cell = cell.pixels_fit(img.pixels(), rune::SurfaceFit::Fit);
            }
            if s.images.failed(&key) {
                cell = cell.border(1.0, t.danger);
            }
            let (thr, uuid) = (thread.to_string(), m.uuid.clone());
            cell.on_press(move |s: &mut State| s.show_image(&thr, &uuid, Pic::Index(i)))
        });
    row().gap(8.0).flex_wrap().px(10.0).children(cells)
}

/// Local image files referenced in a message outside `![alt](path)` (links,
/// inline code, bare paths), shown as compact previews under the message once
/// loaded; a click shows one whole. None until at least one image decoded.
fn referenced_images(
    s: &State,
    thread: &str,
    m: &Message,
    align_end: bool,
    t: &th::Theme,
) -> Option<El> {
    use crate::images::{PREVIEW_MAX_W, PREVIEW_PT};
    let ready = s.images.referenced_ready(&m.uuid);
    if ready.is_empty() {
        return None;
    }
    let cells = ready.into_iter().enumerate().map(|(i, (src, img))| {
        let (w, h) = match img.size() {
            Some([w, h]) if w > 0 && h > 0 => {
                let (w, h) = (w as f32, h as f32);
                let k = (PREVIEW_PT / h).min(PREVIEW_MAX_W / w).min(1.0);
                ((w * k).max(48.0), (h * k).max(48.0))
            }
            _ => (PREVIEW_PT * 4.0 / 3.0, PREVIEW_PT),
        };
        let (thr, uuid) = (thread.to_string(), m.uuid.clone());
        el()
            .key(format!("rimg-{}-{i}", m.uuid))
            .size(w, h)
            .radius(10.0)
            .fill(t.card)
            .border(1.0, t.separator)
            .pixels_fit(img.pixels(), rune::SurfaceFit::Fit)
            .cursor(Cursor::Pointer)
            .role("button")
            .label("Show the image")
            .on_press(move |s: &mut State| s.show_image(&thr, &uuid, Pic::Linked(src.clone())))
    });
    let r = row().gap(8.0).flex_wrap().children(cells);
    Some(if align_end { r.justify_end() } else { r })
}

/// Draws the image files a message's text shows (`![alt](path)`) in their
/// place, as wide as the text and `LINKED_MAX_H` high at most; a click
/// shows one whole.
fn linked_images(
    md: Markdown,
    images: std::collections::HashMap<String, rune::Image>,
    thread: &str,
    uuid: &str,
) -> Markdown {
    let (thread, uuid) = (thread.to_string(), uuid.to_string());
    md.images(move |src| images.get(src).cloned())
        .image_frame(move |img, frame| {
            let Some([w, h]) = frame.image.size() else {
                return img;
            };
            // Still on its way: nothing to see or click.
            if (w, h) == (1, 1) {
                return img;
            }
            let (w, h) = (w as f32, h as f32);
            let (thr, uuid, src) = (thread.clone(), uuid.clone(), frame.src.to_string());
            img.max_w((crate::images::LINKED_MAX_H * w / h).min(w))
                .role("button")
                .on_press(move |s: &mut State| s.show_image(&thr, &uuid, Pic::Linked(src.clone())))
        })
}

/// The image shown whole (see [`State::show_image`]), over everything,
/// fitted to the window; a click anywhere closes it.
pub fn image_viewer(s: &State) -> Option<El> {
    let key = s.images.shown.as_ref()?;
    let close = |s: &mut State| s.images.shown = None;
    let mut img = el().key("image-viewer-img").w_full().h_full();
    if let Some(i) = s.images.get(key) {
        img = img.pixels_fit(i.pixels(), rune::SurfaceFit::Fit);
    }
    Some(
        col()
            .key("image-viewer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(24.0)
            .fill(rune::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.85,
            })
            .role("button")
            .label("Close the image")
            .on_press(close)
            .child(img),
    )
}

fn message(
    s: &State,
    thread: &str,
    m: &Message,
    spans: &[view::HighlightSpan],
    md_style: &MarkdownStyle,
    t: &th::Theme,
) -> El {
    let dark = t.dark;
    match &m.kind {
        MessageKind::Text => {
            let items: Vec<(std::ops::Range<usize>, Highlight)> = spans
                .iter()
                .filter(|h| h.end <= m.markdown.len())
                .map(|h| {
                    let p = h.style.paint(dark);
                    let base = p.fill_alpha as f32 / 255.0;
                    let alpha = if flashing(s, &h.child_id) {
                        0.65
                    } else if p.pulse {
                        pulse_alpha(base, s.pulse)
                    } else {
                        base
                    };
                    let mut hl = Highlight::new()
                        .bg(rgb(p.fill).alpha(alpha))
                        .key(highlight_key(&h.child_id));
                    if let Some(ring) = p.ring {
                        hl = hl.ring(rgb(ring), 1.5);
                    }
                    (h.start..h.end, hl)
                })
                .chain(
                    s.comments_in(thread, &m.uuid)
                        .into_iter()
                        .filter(|(_, r, _)| r.end <= m.markdown.len())
                        .map(|(id, r, open)| (r, super::comments::highlight(id, open, dark))),
                )
                .collect();
            if m.role == Role::User
                && s.editing
                    .as_ref()
                    .is_some_and(|(th_, u)| th_ == thread && *u == m.uuid)
            {
                return editor(s, thread, &m.uuid, t);
            }
            let render = |md: Markdown| {
                let mut md = md.selectable(true).highlights(items);
                // A link handler turns off rune-kit's render cache: only
                // where there can be a link.
                if may_link(&m.markdown) {
                    md = md.on_link_tx(open_link(thread));
                }
                let linked = s.images.linked(&m.uuid);
                if !linked.is_empty() {
                    md = linked_images(md, linked, thread, &m.uuid);
                }
                md.render(md_style).key(md_key(&m.uuid))
            };
            let bubble = if m.role == Role::User {
                let images = prompt_images(s, thread, m, t);
                let referenced = referenced_images(s, thread, m, true, t);
                let c = col().w_full().gap(4.0).items_end().child(prompt_bubble(
                    images,
                    &m.markdown,
                    render,
                    referenced,
                    t,
                ));
                // Under the bubble: when it was sent, faint, and Edit.
                let mut foot = row().gap(2.0).center_y();
                if let Some(at) = m.timestamp.and_then(sent_at) {
                    foot = foot.child(
                        text(at)
                            .font(SENT_AT)
                            .color(t.text3)
                            .opacity(0.8)
                            .selectable(false)
                            .px(4.0),
                    );
                }
                // Edit shows under the pointer; the row keeps its height so
                // nothing jumps.
                if view::edit_target(&s.model, thread, &m.uuid).is_some() {
                    let shown = s.hover_msg.as_deref() == Some(m.uuid.as_str());
                    let (thr, uuid) = (thread.to_string(), m.uuid.clone());
                    let mut edit =
                        th::ghost("Edit", Some(&icons::PENCIL), format!("edit-{}", m.uuid), t);
                    edit = if shown {
                        edit.on_press_tx(move |s: &mut State, tx: &mut Tx| {
                            s.start_edit(&thr, &uuid, tx)
                        })
                    } else {
                        edit.opacity(0.0)
                    };
                    foot = foot.child(edit);
                }
                let c = match &m.note {
                    Some(note) => c.child(note_pill(s, &m.uuid, note, t)),
                    None => c,
                };
                c.child(foot)
            } else {
                let body = render(message_markdown(&m.markdown));
                let body = match referenced_images(s, thread, m, false, t) {
                    Some(strip) => col().w_full().gap(8.0).child(body).child(strip),
                    None => body,
                };
                conclusion_frame(s, thread, m, body, t)
            };
            let (uuid, thr) = (m.uuid.clone(), thread.to_string());
            let (uuid2, thr2) = (m.uuid.clone(), thread.to_string());
            let hover_id = m.uuid.clone();
            let mut wrap = el()
                .w_full()
                .child(bubble)
                .on_selection_change(move |s: &mut State, ch: &SelectionChange, _tx: &mut Tx| {
                    on_selection(s, &thr, &uuid, ch)
                })
                .on_hover_change(move |s: &mut State, hovered: bool, _tx: &mut Tx| {
                    if hovered {
                        s.hover_msg = Some(hover_id.clone());
                    } else if s.hover_msg.as_deref() == Some(hover_id.as_str()) {
                        s.hover_msg = None;
                    }
                });
            // Clicks look for a highlight under them: a branch's or a comment's.
            if !spans.is_empty() || !s.comments_in(thread, &m.uuid).is_empty() {
                let (uuid3, thr3) = (m.uuid.clone(), thread.to_string());
                wrap = wrap
                    .on_press_tx(move |s: &mut State, tx: &mut Tx| on_press(s, &thr2, &uuid2, tx))
                    .on_secondary_press(move |s: &mut State, p: PointerPress, tx: &mut Tx| {
                        on_secondary_press(s, &thr3, &uuid3, p, tx)
                    });
            }
            wrap
        }
        // Thinking and tools are folded into activity blocks before this.
        MessageKind::Thinking | MessageKind::ToolUse { .. } | MessageKind::ToolResult { .. } => {
            el()
        }
        MessageKind::Notice => row()
            .gap(8.0)
            .center_y()
            .child(el().h(1.0).grow(1.0).fill(t.separator))
            .child(
                text(view::one_line(&m.markdown, 160))
                    .font(ty::SMALL)
                    .color(t.text3)
                    .shrink()
                    .min_w(0.0)
                    .truncate(),
            )
            .child(el().h(1.0).grow(1.0).fill(t.separator)),
    }
}

/// Burrow's note in front of a prompt (docs/CONCLUSIONS.md), folded into
/// a pill under it: what the agent was told about marked branches, or a
/// branch's scope. A click unfolds it.
fn note_pill(s: &State, uuid: &str, note: &str, t: &th::Theme) -> El {
    let open = s.open_notes.contains(uuid);
    let branches = note.matches("\n- Branch ").count();
    let label = match branches {
        0 => "Burrow's note".to_string(),
        1 => "1 marked branch".to_string(),
        n => format!("{n} marked branches"),
    };
    let id = uuid.to_string();
    let pill = th::pill(&label, Some(&icons::MARK), format!("note-{uuid}"), t)
        .help(if open {
            "Fold what the agent was told"
        } else {
            "What the agent was told with this message"
        })
        .on_press(move |s: &mut State| {
            if !s.open_notes.remove(&id) {
                s.open_notes.insert(id.clone());
            }
        });
    let mut c = col().gap(4.0).items_end().max_w(560.0).child(pill);
    if open {
        c = c.child(
            el().padding(8.0).px(10.0).radius(8.0).fill(t.raised).child(
                text(note.to_string())
                    .font(ty::SMALL)
                    .color(t.text_secondary)
                    .wrap()
                    .selectable(true),
            ),
        );
    }
    c
}

/// An agent reply in a branch: badged when it is the branch's conclusion;
/// the latest reply otherwise offers, under the pointer, "Use as
/// conclusion" (earlier ones don't, to keep the conversation tight).
fn conclusion_frame(s: &State, thread: &str, m: &Message, body: El, t: &th::Theme) -> El {
    let Some(th_) = s
        .model
        .thread(thread)
        .filter(|t| t.anchor.as_ref().is_some_and(|a| !a.handover))
    else {
        return body;
    };
    let is_it = th_.conclusion.as_ref().filter(|c| c.message_uuid == m.uuid);
    if let Some(c) = is_it {
        let label = if c.stale {
            "Conclusion \u{00b7} outdated"
        } else {
            "Conclusion"
        };
        return col().w_full().gap(4.0).child(body).child(
            row().child(
                th::pill(
                    label,
                    Some(&icons::CHECK),
                    format!("conclusion-{}", m.uuid),
                    t,
                )
                .help("What the thread above is told of this branch"),
            ),
        );
    }
    let latest = s
        .model
        .transcript(thread)
        .and_then(|tr| {
            tr.messages()
                .iter()
                .rev()
                .find(|x| x.role == Role::Assistant && x.kind == MessageKind::Text)
        })
        .is_some_and(|x| x.uuid == m.uuid);
    if !latest || th_.state.is_busy() {
        return body;
    }
    let shown = s.hover_msg.as_deref() == Some(m.uuid.as_str());
    let (thr, uuid) = (thread.to_string(), m.uuid.clone());
    let mut use_it = th::ghost(
        "Use as conclusion",
        Some(&icons::CHECK),
        format!("use-conclusion-{}", m.uuid),
        t,
    );
    use_it = if shown {
        use_it.on_press(move |s: &mut State| s.use_as_conclusion(&thr, &uuid))
    } else {
        use_it.opacity(0.0)
    };
    col()
        .w_full()
        .gap(2.0)
        .child(body)
        .child(row().child(use_it))
}

/// The time under a prompt: small, so it doesn't compete with the text.
const SENT_AT: TextStyle = TextStyle::new(11.0, 420.0);

/// When a prompt was sent (Unix ms), in local time.
fn sent_at(ms: i64) -> Option<String> {
    use chrono::{Local, TimeZone};
    let at = Local.timestamp_millis_opt(ms).single()?;
    let now = Local
        .timestamp_millis_opt(super::overlays::now_ms())
        .single()?;
    Some(sent_label(at.naive_local(), now.naive_local()))
}

/// "14:32" today, "Mon 14:32" in the last week, "21 Dec 14:32" this
/// year, "21 Dec 2025 14:32" before.
fn sent_label(at: chrono::NaiveDateTime, now: chrono::NaiveDateTime) -> String {
    use chrono::Datelike;
    let days = (now.date() - at.date()).num_days();
    let fmt = if days == 0 {
        "%H:%M"
    } else if (1..7).contains(&days) {
        "%a %H:%M"
    } else if at.year() == now.year() {
        "%-d %b %H:%M"
    } else {
        "%-d %b %Y %H:%M"
    };
    at.format(fmt).to_string()
}

/// Links in `thread`'s messages: web links open in the browser, file
/// links in the file's default app (see `links`).
fn open_link(thread: &str) -> impl Fn(&mut State, &str, &mut Tx) + 'static {
    let thread = thread.to_string();
    move |s, url, tx| s.open_link(Some(&thread), url, tx)
}

/// Whether Markdown source can hold a link: an inline link or image
/// (`](`), a reference definition (`]:`), an autolink or HTML (`<`), or a
/// bare URL rune-kit links (`://`, `www.`). Errs towards yes.
fn may_link(md: &str) -> bool {
    ["](", "]:", "<", "://", "www."]
        .iter()
        .any(|p| md.contains(p))
}

/// Editing a sent prompt. Sending rewrites the thread from it on, or (where
/// that can't be done) makes a new branch from the turn before it, or a new
/// session for a first prompt; the original then stays.
fn editor(s: &State, thread: &str, uuid: &str, t: &th::Theme) -> El {
    let target = view::edit_target(&s.model, thread, uuid);
    let (send_label, note) = match target {
        Some(view::EditTarget::NewRoot { .. }) => (
            "Send as new session",
            "Starts a new session in the same folder; this one stays as it is.",
        ),
        _ => (
            "Send as new branch",
            "Branches from the reply before this message; this thread stays as it is. Make the branch main to open it in this thread's place.",
        ),
    };
    col()
        .key("editor")
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .px(14.0)
        .radius(16.0)
        .fill(t.raised)
        .border(1.0, t.accent)
        .child(
            text_input(&s.edit_text, ty::INPUT)
                .key("edit-input")
                .label("Edit message")
                .w_full()
                .on_edit(|s: &mut State| &mut s.edit_text)
                .on_submit(|s: &mut State, tx: &mut Tx| s.submit_edit(tx))
                .on_escape(|s: &mut State, _tx: &mut Tx| s.editing = None),
        )
        .child(
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(
                    text(note)
                        .font(ty::SMALL)
                        .color(t.text3)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    th::ghost("Cancel", None, "edit-cancel", t)
                        .on_press(|s: &mut State| s.editing = None),
                )
                .child(
                    th::primary(send_label, Some(&icons::BRANCH), "edit-send", t)
                        .on_press_tx(|s: &mut State, tx: &mut Tx| s.submit_edit(tx)),
                ),
        )
}

/// A run of thinking and tool steps: one line when folded ("Used 4 tools ·
/// kagi_search, navigate"), each step with its result when open.
fn activity(
    a: &view::Activity,
    thread: &str,
    cwd: &str,
    open: bool,
    open_steps: &[usize],
    t: &th::Theme,
) -> El {
    let key = a.key.clone();
    let running = a.running();
    let glyph = if a.tool_count() == 0 {
        &icons::SPARK
    } else {
        &icons::TOOL
    };
    let mut head = row()
        .key(format!("activity-{}", a.key))
        .gap(8.0)
        .padding(6.0)
        .px(10.0)
        .radius(10.0)
        .center_y()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(if open { "Hide steps" } else { "Show steps" })
        .on_press(move |s: &mut State| {
            if !s.open_activity.remove(&key) {
                s.open_activity.insert(key.clone());
            }
        })
        .child(icon(glyph, 15.0).color(if running.is_some() { t.accent } else { t.text3 }));
    let summary = match running {
        Some(view::Step::Tool { name, detail, .. }) => {
            format!("{name} \u{00b7} {}", view::one_line(detail, 80))
        }
        _ => a.summary(),
    };
    let mut label = text(summary)
        .font(ty::UI)
        .color(t.text_secondary)
        .truncate()
        .shrink()
        .min_w(0.0);
    if running.is_some() {
        label = label.looping(super::ACTIVITY.spec());
    }
    head = head.child(label).child(
        icon(
            if open {
                &icons::CHEVRON_DOWN
            } else {
                &icons::CHEVRON_RIGHT
            },
            14.0,
        )
        .color(t.text3),
    );
    let mut block = col().gap(2.0).child(row().child(head));
    if open {
        let mut steps = col()
            .gap(8.0)
            .padding(12.0)
            .radius(12.0)
            .fill(t.card)
            .border(1.0, t.separator);
        for (i, step) in a.steps.iter().enumerate() {
            steps = steps.child(match step {
                view::Step::Thinking { text: body } => col()
                    .gap(3.0)
                    .child(
                        row()
                            .gap(6.0)
                            .center_y()
                            .child(icon(&icons::SPARK, 13.0).color(t.text3))
                            .child(text("Thinking").font(ty::SMALL).color(t.text3)),
                    )
                    .child(
                        text(body.trim().to_string())
                            .font(ty::SMALL)
                            .color(t.text_secondary)
                            .wrap(),
                    ),
                view::Step::Tool { .. } => {
                    tool_step(step, &a.key, i, open_steps.contains(&i), thread, cwd, t)
                }
            });
        }
        block = block.child(steps);
    }
    block
}

/// One tool step. Folded: its name, the first line of what it was called
/// with, and a line of its result. A click on its head unfolds the whole
/// command and result; the files it touches stay links either way.
#[allow(clippy::too_many_arguments)]
fn tool_step(
    step: &view::Step,
    key: &str,
    i: usize,
    open: bool,
    thread: &str,
    cwd: &str,
    t: &th::Theme,
) -> El {
    let view::Step::Tool {
        name,
        server,
        detail,
        files,
        line,
        result,
    } = step
    else {
        return el();
    };
    let id = (key.to_string(), i);
    let mut head = row()
        .key(format!("step-{key}-{i}"))
        .w_full()
        .gap(6.0)
        .center_y()
        .radius(6.0)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(if open { "Fold step" } else { "Unfold step" })
        .on_press(move |s: &mut State| {
            if !s.open_steps.remove(&id) {
                s.open_steps.insert(id.clone());
            }
        })
        .child(text(name.clone()).font(ty::UI_STRONG).color(t.text));
    if let Some(sv) = server {
        head = head.child(text(sv.clone()).font(ty::SMALL).color(t.text3));
    }
    let folded_detail = files.is_empty() && !open && !detail.trim().is_empty();
    head = head.child(if folded_detail {
        text(view::first_line(detail))
            .font(ty::MONO)
            .color(t.text_secondary)
            .truncate()
            .grow(1.0)
            .min_w(0.0)
    } else {
        el().grow(1.0)
    });
    head = head.child(
        icon(
            if open {
                &icons::CHEVRON_DOWN
            } else {
                &icons::CHEVRON_RIGHT
            },
            13.0,
        )
        .color(t.text3),
    );
    let mut c = col().gap(3.0).min_w(0.0).child(head);
    // A step that is about files names them, to open.
    for (n, f) in files.iter().enumerate() {
        c = c.child(file_row(
            thread,
            f,
            &view::relative_to(f, cwd),
            line.filter(|_| files.len() == 1),
            format!("file-{key}-{i}-{n}"),
            t,
        ));
    }
    if files.is_empty() && open && !detail.trim().is_empty() {
        c = c.child(
            text(detail.trim().to_string())
                .font(ty::MONO)
                .color(t.text_secondary)
                .wrap_anywhere(),
        );
    }
    c.child(match result {
        Some((preview, is_error)) => {
            let body = text(if preview.is_empty() {
                "(no output)".to_string()
            } else {
                preview.clone()
            })
            .font(ty::MONO)
            .color(if *is_error { t.danger } else { t.text3 })
            .grow(1.0)
            .min_w(0.0);
            row()
                .gap(6.0)
                .child(
                    icon(
                        if *is_error {
                            &icons::CLOSE
                        } else {
                            &icons::CHECK
                        },
                        13.0,
                    )
                    .color(if *is_error { t.danger } else { t.text3 }),
                )
                // An error is shown whole: it says what went wrong.
                .child(if open || *is_error {
                    body.wrap_anywhere()
                } else {
                    body.truncate()
                })
        }
        None => text("running\u{2026}")
            .font(ty::SMALL)
            .color(t.accent)
            .looping(super::STEP.spec()),
    })
}

/// A file a step reads or changes, labelled `label`; a click opens it in
/// the code editor.
fn file_row(
    thread: &str,
    file: &str,
    label: &str,
    line: Option<u32>,
    key: String,
    t: &th::Theme,
) -> El {
    let label = match line {
        Some(n) => format!("{label}:{n}"),
        None => label.to_string(),
    };
    let (thread, path) = (thread.to_string(), file.to_string());
    row().child(
        el().key(key)
            .min_w(0.0)
            .shrink()
            .radius(4.0)
            .hover_fill(t.hover)
            .cursor(Cursor::Pointer)
            .role("link")
            .label(format!("Open {label}"))
            .help("Open in your code editor")
            .child(text(label).font(ty::MONO).color(t.accent).wrap())
            .on_press(move |s: &mut State| s.open_path(Some(&thread), &path, line)),
    )
}

/// A failed turn: what happened and, when known, what to do. With
/// `resume` (the thread, when its session can go on), a Continue button
/// sends it a message so the agent picks up where it stopped.
fn error_block(thread: &str, message: &str, resume: Option<String>, t: &th::Theme) -> El {
    let mut block = row()
        .key("turn-error")
        .gap(10.0)
        .padding(12.0)
        .radius(12.0)
        .center_y()
        .fill(t.danger.alpha(0.10))
        .border(1.0, t.danger.alpha(0.35))
        .child(icon(&icons::WARNING, 17.0).color(t.danger))
        .child(
            Markdown::new(message.to_string())
                .on_link_tx(open_link(thread))
                .render(&th::markdown(t, false))
                .grow(1.0)
                .min_w(0.0),
        );
    if let Some(thread) = resume {
        block = block.child(
            th::secondary("Continue", None, "turn-continue", t).on_press(move |s: &mut State| {
                s.send(ClientMsg::SendMessage {
                    thread: thread.clone(),
                    text: burrow_protocol::CONTINUE_PROMPT.into(),
                    attachments: Vec::new(),
                    refine: false,
                });
            }),
        );
    }
    block
}

/// Click on a message: if it lands on a highlight, open that thread
/// (SPEC §6.3).
fn on_press(s: &mut State, thread: &str, uuid: &str, tx: &mut Tx) {
    let _ = s;
    let Some(p) = tx.press_point() else { return };
    highlight_at(
        thread,
        uuid,
        (p.window_x, p.window_y),
        tx,
        |s, hit, tx| match hit {
            Some(Hit::Branch(child)) => s.open_child(&child, tx),
            Some(Hit::Comment(id)) => s.open_comment(id, tx),
            None => {}
        },
    );
}

/// Right-click on a message with highlights: the thread menu of the one
/// under the pointer, else Copy for the selected text (this handler takes
/// the place of the text's own menu).
fn on_secondary_press(s: &mut State, thread: &str, uuid: &str, p: PointerPress, tx: &mut Tx) {
    let _ = s;
    let at = (p.x, p.y);
    highlight_at(thread, uuid, at, tx, move |s, hit, tx| match hit {
        Some(Hit::Branch(child)) => menu::open(s, &child, at, MenuKind::Thread),
        Some(Hit::Comment(id)) => s.open_comment(id, tx),
        None if s.selected_text.is_some() => menu::open(s, "", at, MenuKind::Text),
        None => {}
    });
}

/// What a click on a message's text landed on.
enum Hit {
    /// A branch's highlight: its child thread.
    Branch(String),
    /// A comment's mark.
    Comment(u64),
}

/// The child whose highlight in message `uuid` is at window point
/// (`x`, `y`), handed to `then` (None if there is none). Hit-tests the
/// rendered text under the point, maps the offset in that text element
/// back to the Markdown source, and looks the source offset up among the
/// message's highlights.
fn highlight_at(
    thread: &str,
    uuid: &str,
    (x, y): (f32, f32),
    tx: &mut Tx,
    then: impl Fn(&mut State, Option<Hit>, &mut Tx) + 'static,
) {
    let key = md_key(uuid);
    let (thread, uuid) = (thread.to_string(), uuid.to_string());
    tx.read_elements(move |s: &mut State, els: &[ElementInfo], tx: &mut Tx| {
        let inside = |r: [f32; 4]| x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3];
        let under: Vec<&ElementInfo> = els
            .iter()
            .filter(|e| !e.exiting && e.path.contains(&key) && inside(e.rect))
            .collect();
        // A comment's mark (keyed `cm-{id}`) takes the click before a
        // branch's under it.
        if let Some(id) = under
            .iter()
            .filter_map(|e| e.key.as_deref()?.strip_prefix("cm-")?.parse::<u64>().ok())
            .find(|id| s.comments.iter().any(|c| c.id == *id))
        {
            then(s, Some(Hit::Comment(id)), tx);
            return;
        }
        // Rune draws each highlight line as a mark element keyed by the
        // highlight's key: that names the child directly.
        if let Some(child) = under
            .iter()
            .filter_map(|e| e.key.as_deref()?.strip_prefix("hl-"))
            .find(|c| s.model.thread(c).is_some())
        {
            then(s, Some(Hit::Branch(child.to_string())), tx);
            return;
        }
        // Otherwise hit-test the text and look the source offset up.
        let Some(hit) = under
            .iter()
            .filter(|e| e.text.is_some() && !e.path.contains("#mark"))
            .max_by_key(|e| e.path.len())
        else {
            then(s, None, tx);
            return;
        };
        let (path, el_text) = (hit.path.clone(), hit.text.clone().unwrap_or_default());
        tx.text_offset_at(
            path.clone(),
            x,
            y,
            move |s: &mut State, off, tx: &mut Tx| {
                let Some(off) = off else {
                    return then(s, None, tx);
                };
                let Some(src) = s
                    .model
                    .transcript(&thread)
                    .and_then(|t| t.message(&uuid))
                    .map(|m| m.markdown.clone())
                else {
                    return then(s, None, tx);
                };
                let hint = locate::block_index_from_path(&path, &key)
                    .and_then(|i| locate::top_level_blocks(&src).get(i).map(|r| r.start));
                let hit = locate::locate_point(&src, &el_text, off, hint).and_then(|at| {
                    s.comment_at(&thread, &uuid, at)
                        .map(Hit::Comment)
                        .or_else(|| {
                            view::highlight_at(&s.model, &thread, &uuid, at).map(Hit::Branch)
                        })
                });
                then(s, hit, tx);
            },
        );
    });
}

/// Selection → source offsets → validated `Selection` (or a flash / hint).
fn on_selection(s: &mut State, thread: &str, uuid: &str, ch: &SelectionChange) {
    if ch.dragging() {
        return;
    }
    let Some(sel) = ch.selection() else {
        s.selection = None;
        s.selection_hint = None;
        s.selected_text = None;
        s.selected_at = None;
        return;
    };
    s.selected_text = Some(sel.text().to_string()).filter(|t| !t.trim().is_empty());
    s.selected_at = None;
    // A trace can be copied from, not branched from.
    if burrow_client::is_trace_key(thread) {
        s.selection = None;
        s.selection_hint = None;
        return;
    }
    let Some(src) = s
        .model
        .transcript(thread)
        .and_then(|t| t.message(uuid))
        .map(|m| m.markdown.clone())
    else {
        return;
    };
    let key = md_key(uuid);
    let hint = sel
        .texts()
        .first()
        .and_then(|t| locate::block_index_from_path(t.path(), &key))
        .and_then(|i| locate::top_level_blocks(&src).get(i).map(|r| r.start));
    let Some(range) = locate::locate(&src, sel.text(), hint) else {
        s.selection = None;
        return;
    };
    let (a, b) = selection::trim(&src, range.start, range.end);
    if a < b {
        s.selected_at = Some((thread.to_string(), uuid.to_string(), a..b));
    }
    match selection::check(&s.model, thread, uuid, range.start, range.end) {
        Ok(v) => {
            s.selection = Some(v);
            s.selection_hint = None;
        }
        Err(SelectionError::Overlap(child)) => {
            // D11: no button; the existing highlight flashes.
            s.selection = None;
            s.flash = Some((child, rune::time::now()));
        }
        Err(e) => {
            s.selection = None;
            s.selection_hint = Some(e.explain());
        }
    }
}

/// Under the reply that ends a turn: branch from there (a checkpoint branch
/// of that turn, whatever came after it).
fn reply_actions(thread: &str, reply: &str, t: &th::Theme) -> El {
    let (thr, uuid) = (thread.to_string(), reply.to_string());
    let fork = el()
        .key(format!("fork-{reply}"))
        .size(26.0, 26.0)
        .radius(7.0)
        .center()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label("Branch from this reply")
        .child(icon(&icons::BRANCH, 15.0).color(t.text3))
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.start_reply_fork(&thr, &uuid, tx));
    row()
        .key(format!("reply-actions-{reply}"))
        .w_full()
        .child(fork)
}

/// The options of the questions a reply asks without waiting (Codex's
/// `request_user_input_async`), as buttons that send the option.
fn reply_questions(thread: &str, m: &Message, t: &th::Theme) -> El {
    let several = m.questions.iter().filter(|q| !q.options.is_empty()).count() > 1;
    let mut c = col().key(format!("reply-questions-{}", m.uuid)).gap(8.0);
    for (qi, q) in m.questions.iter().enumerate() {
        if q.options.is_empty() {
            continue;
        }
        let mut opts = row().gap(6.0).flex_wrap();
        for (oi, o) in q.options.iter().enumerate() {
            let (thr, msg) = (thread.to_string(), view::reply_choice(&m.questions, qi, o));
            opts = opts.child(
                text(o.clone())
                    .font(ty::UI)
                    .wrap()
                    .padding(6.0)
                    .px(11.0)
                    .radius(8.0)
                    .color(t.text_secondary)
                    .border(1.0, t.card_border)
                    .hover_fill(t.hover)
                    .cursor(Cursor::Pointer)
                    .role("button")
                    .label(o.clone())
                    .key(format!("reply-q{qi}-{oi}"))
                    .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                        s.send_text(&thr, msg.clone(), tx)
                    }),
            );
        }
        if several {
            c = c.child(text(q.title.clone()).font(ty::SMALL).color(t.text3).wrap());
        }
        c = c.child(opts);
    }
    c
}

/// Something waits further down a branch (SPEC §6.7): a grey ring if a
/// descendant needs input, else a grey dot for done & unread ones.
pub(crate) fn below_mark(b: view::Below, t: &th::Theme) -> El {
    let m = if b.needs_input {
        el().size(7.0, 7.0)
            .radius(3.5)
            .border(1.5, t.text_secondary)
    } else {
        dot(t.text_secondary, 7.0)
    };
    m.help(b.label())
}

/// Branch point after a turn: one chip per checkpoint branch forked there.
fn checkpoint_row(s: &State, after: &str, kids: &[Thread], original: Option<El>, dark: bool) -> El {
    let t = th::theme(dark);
    let mut chips = row().gap(6.0).flex_wrap().grow(1.0).min_w(0.0);
    if let Some(o) = original {
        chips = chips.child(o);
    }
    for k in kids {
        let style = view::HighlightStyle::in_model(&s.model, k);
        let archived = style.kind == HighlightKind::Archived;
        let mut c = if archived {
            t.separator
        } else {
            thread_color(k, dark)
        };
        if style.kind == HighlightKind::Running {
            c = c.alpha(pulse_alpha(1.0, s.pulse).min(1.0));
        }
        let id = k.id.clone();
        let flash = flashing(s, &k.id);
        let parent_backend = k
            .parent_id
            .as_deref()
            .and_then(|p| s.model.thread(p))
            .map(|p| p.backend.as_str());
        let mut chip = row()
            .key(highlight_key(&k.id))
            .gap(6.0)
            .padding(6.0)
            .radius(12.0)
            .center_y()
            .border(1.0, if flash { c } else { t.separator })
            .fill(if flash { c.alpha(0.25) } else { t.raised })
            .hover_fill(t.hover)
            .cursor(Cursor::Pointer)
            .role("button")
            .label(format!(
                "Open branch: {}",
                k.question.as_deref().unwrap_or("")
            ))
            .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open_child(&id, tx))
            .child(dot(c, 8.0))
            .child(
                text(view::words(k.question.as_deref().unwrap_or("branch"), 7))
                    .font(ty::UI)
                    .color(if archived { t.text3 } else { t.text })
                    .truncate(),
            );
        if parent_backend.is_some_and(|p| p != k.backend) {
            chip = chip.child(
                text(burrow_protocol::backends::short_label(&k.backend))
                    .font(ty::SMALL)
                    .color(t.text3),
            );
        }
        if style.kind == HighlightKind::NeedsInput {
            chip = chip.child(text("needs input").font(ty::SMALL).color(t.text_secondary));
        }
        if style.dot {
            chip = chip.child(dot(c, 6.0));
        }
        if style.below.any() {
            chip = chip
                .child(below_mark(style.below, &t))
                .help(style.below.label());
        }
        chips = chips.child(menu::on_thread(chip, &k.id));
    }
    row()
        .key(format!("checkpoints-{after}"))
        .w_full()
        .gap(8.0)
        .center_y()
        .child(icon(&icons::BRANCH, 16.0).color(t.text3))
        .child(chips)
}

/// The tool call waiting for approval: what the agent says it is for, the
/// call (unfolding to the whole command), what exactly is asked, and the
/// agent's own review of it (Copilot's Assisted mode).
fn permission_card(
    thread: &str,
    p: &PermissionRequest,
    backend: &str,
    open: bool,
    dark: bool,
) -> El {
    let t = th::theme(dark);
    let (a, d) = (thread.to_string(), thread.to_string());
    let (ida, idd) = (p.id.clone(), p.id.clone());
    let mut card = col()
        .key("permission")
        .gap(10.0)
        .padding(14.0)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.accent.alpha(0.5))
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(icon(&icons::TOOL, 16.0).color(t.accent))
                .child(
                    text(format!(
                        "{} wants to run a tool",
                        burrow_protocol::backends::short_label(backend)
                    ))
                    .font(ty::UI_STRONG)
                    .color(t.text),
                ),
        );
    if let Some(i) = &p.context.intention {
        card = card.child(text(i.clone()).font(ty::UI).color(t.text).wrap());
    }
    let shown = match (&p.detail, open) {
        (Some(full), true) => full.clone(),
        _ => p.summary.clone(),
    };
    let mut call = row()
        .key("perm-call")
        .gap(6.0)
        .padding(8.0)
        .px(10.0)
        .radius(8.0)
        .fill(t.raised)
        .child(
            text(shown)
                .font(ty::MONO)
                .color(t.text_secondary)
                .wrap()
                .shrink()
                .min_w(0.0),
        );
    if p.detail.is_some() {
        let id = p.id.clone();
        call = call
            .cursor(Cursor::Pointer)
            .hover_fill(t.hover)
            .role("button")
            .label(if open {
                "Hide the whole command"
            } else {
                "Show the whole command"
            })
            .on_press(move |s: &mut State| {
                s.open_permission = if s.open_permission.as_deref() == Some(&id) {
                    None
                } else {
                    Some(id.clone())
                };
            })
            .child(
                icon(
                    if open {
                        &icons::CHEVRON_DOWN
                    } else {
                        &icons::CHEVRON_RIGHT
                    },
                    14.0,
                )
                .color(t.text3),
            );
    }
    card = card.child(call);
    if let Some(r) = &p.context.reason {
        card = card.child(text(r.clone()).font(ty::SMALL).color(t.text3).wrap());
    }
    if let Some(r) = &p.context.review {
        let (glyph, tone, verdict) = if r.approve {
            (&icons::CHECK, t.accent, "Assisted review: looks safe")
        } else {
            (
                &icons::WARNING,
                t.danger,
                "Assisted review: needs your approval",
            )
        };
        let mut body = col()
            .gap(3.0)
            .shrink()
            .min_w(0.0)
            .child(text(verdict).font(ty::UI_STRONG).color(tone))
            .child(text(r.rationale.clone()).font(ty::UI).color(t.text).wrap());
        if let Some(m) = &r.model {
            body = body.child(text(m.clone()).font(ty::SMALL).color(t.text3));
        }
        card = card.child(
            row()
                .key("perm-review")
                .gap(8.0)
                .padding(8.0)
                .px(10.0)
                .radius(8.0)
                .fill(tone.alpha(0.08))
                .border(1.0, tone.alpha(0.35))
                .child(icon(glyph, 15.0).color(tone))
                .child(body),
        );
    }
    card.child(
        row()
            .gap(8.0)
            .child(
                th::primary("Allow", Some(&icons::CHECK), "perm-allow", &t).on_press(
                    move |s: &mut State| {
                        s.send(ClientMsg::AnswerPermission {
                            thread: a.clone(),
                            req_id: ida.clone(),
                            allow: true,
                            updated_input: None,
                            message: None,
                        });
                    },
                ),
            )
            .child(
                th::secondary("Deny", Some(&icons::CLOSE), "perm-deny", &t).on_press(
                    move |s: &mut State| {
                        s.send(ClientMsg::AnswerPermission {
                            thread: d.clone(),
                            req_id: idd.clone(),
                            allow: false,
                            updated_input: None,
                            message: None,
                        });
                    },
                ),
            ),
    )
}

/// One AskUserQuestion question as the tool sends it.
struct Question {
    question: String,
    header: String,
    options: Vec<(String, String)>,
    multi: bool,
}

fn questions(input: &Value) -> Vec<Question> {
    input["questions"]
        .as_array()
        .map(|qs| {
            qs.iter()
                .take(4)
                .map(|q| Question {
                    question: q["question"].as_str().unwrap_or("").to_string(),
                    header: q["header"].as_str().unwrap_or("").to_string(),
                    options: q["options"]
                        .as_array()
                        .map(|os| {
                            os.iter()
                                .map(|o| {
                                    (
                                        o["label"].as_str().unwrap_or("").to_string(),
                                        o["description"].as_str().unwrap_or("").to_string(),
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    multi: q["multiSelect"].as_bool().unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The answers object AskUserQuestion expects in `updated_input`:
/// question text → chosen label(s) (comma-separated) or the typed answer.
pub(crate) fn answers(s: &State, p: &PermissionRequest) -> Value {
    let mut out = serde_json::Map::new();
    for (i, q) in questions(&p.input).iter().enumerate() {
        let typed = s.other[i].text.trim().to_string();
        let picked = s.picks.get(&(p.id.clone(), i)).cloned().unwrap_or_default();
        let answer = if !typed.is_empty() {
            typed
        } else {
            picked.join(", ")
        };
        out.insert(q.question.clone(), Value::String(answer));
    }
    let mut input = p.input.clone();
    if let Some(obj) = input.as_object_mut() {
        obj.insert("answers".into(), Value::Object(out));
    }
    input
}

fn question_card(s: &State, thread: &str, p: &PermissionRequest, dark: bool) -> El {
    let t = th::theme(dark);
    let mut card = col()
        .key("question")
        .gap(12.0)
        .padding(14.0)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.accent.alpha(0.5));
    // What the agent says about its questions (Copilot's `ask_user` message).
    if let Some(why) = &p.context.intention {
        card = card.child(
            Markdown::new(why.clone())
                .selectable(true)
                .render(&th::markdown(&t, false))
                .w_full(),
        );
    }
    let qs = questions(&p.input);
    let mut picks_map: HashMap<usize, Vec<String>> = HashMap::new();
    for (i, q) in qs.iter().enumerate() {
        let picked = s.picks.get(&(p.id.clone(), i)).cloned().unwrap_or_default();
        picks_map.insert(i, picked.clone());
        let mut opts = row().gap(6.0).flex_wrap();
        for (label, desc) in &q.options {
            let on = picked.contains(label);
            let (req, l, multi) = (p.id.clone(), label.clone(), q.multi);
            opts = opts.child(
                super::choice(label, format!("q{i}-{label}"), on, dark)
                    .label(if desc.is_empty() {
                        label.clone()
                    } else {
                        format!("{label}: {desc}")
                    })
                    .on_press(move |s: &mut State| {
                        let v = s.picks.entry((req.clone(), i)).or_default();
                        if multi {
                            if let Some(pos) = v.iter().position(|x| *x == l) {
                                v.remove(pos);
                            } else {
                                v.push(l.clone());
                            }
                        } else {
                            *v = vec![l.clone()];
                        }
                    }),
            );
        }
        let mut block = col().gap(6.0);
        if !q.header.is_empty() {
            block = block.child(
                text(q.header.clone())
                    .font(ty::SECTION)
                    .color(t.text_secondary),
            );
        }
        block = block
            .child(text(q.question.clone()).color(t.text).wrap())
            .child(opts);
        let descs: Vec<String> = q
            .options
            .iter()
            .filter(|(_, d)| !d.is_empty())
            .map(|(l, d)| format!("{l}: {d}"))
            .collect();
        if !descs.is_empty() {
            block = block.child(
                text(descs.join("  \u{00b7}  "))
                    .font(ty::SMALL)
                    .color(t.text_secondary)
                    .wrap(),
            );
        }
        block = block.child(
            text_input(&s.other[i], ty::INPUT)
                .key(format!("q{i}-other"))
                .label("Other answer")
                .placeholder("Other\u{2026}", t.text3)
                .w_full()
                .padding(7.0)
                .px(10.0)
                .radius(8.0)
                .fill(t.raised)
                .on_edit(move |s: &mut State| &mut s.other[i]),
        );
        card = card.child(block);
    }
    let ready = qs.iter().enumerate().all(|(i, _)| {
        !picks_map.get(&i).is_none_or(Vec::is_empty) || !s.other[i].text.trim().is_empty()
    });
    let (th, th2) = (thread.to_string(), thread.to_string());
    let (req, req2) = (p.id.clone(), p.id.clone());
    let pending = p.clone();
    let mut submit = th::primary("Answer", Some(&icons::CHECK), "q-submit", &t);
    if ready {
        submit = submit.on_press(move |s: &mut State| {
            let input = answers(s, &pending);
            s.send(ClientMsg::AnswerPermission {
                thread: th.clone(),
                req_id: req.clone(),
                allow: true,
                updated_input: Some(input),
                message: None,
            });
            s.picks.retain(|(r, _), _| *r != req);
            for e in s.other.iter_mut() {
                e.clear();
            }
        });
    } else {
        submit = submit.opacity(0.5);
    }
    card.child(
        row()
            .gap(8.0)
            .child(submit)
            .child(link("Skip", "q-skip", dark).on_press(move |s: &mut State| {
                s.send(ClientMsg::AnswerPermission {
                    thread: th2.clone(),
                    req_id: req2.clone(),
                    allow: false,
                    updated_input: None,
                    message: Some("The user chose not to answer.".into()),
                });
            })),
    )
}

#[cfg(test)]
mod tests {
    use super::sent_label;
    use chrono::NaiveDateTime;

    fn t(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn sent_times_get_shorter_the_closer_they_are() {
        let now = t("2026-12-22 10:00");
        assert_eq!(sent_label(t("2026-12-22 08:05"), now), "08:05");
        assert_eq!(sent_label(t("2026-12-21 23:59"), now), "Mon 23:59");
        assert_eq!(sent_label(t("2026-12-16 09:00"), now), "Wed 09:00");
        assert_eq!(sent_label(t("2026-12-15 09:00"), now), "15 Dec 09:00");
        assert_eq!(sent_label(t("2025-12-30 17:45"), now), "30 Dec 2025 17:45");
    }
}
