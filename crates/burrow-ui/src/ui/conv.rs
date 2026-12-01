//! One conversation pane: the focused thread, or its parent on the left in
//! the split layout. Highlights (SPEC §6.3) are painted from the stored
//! source offsets; clicking one opens its thread. Checkpoint branches show
//! as a branch-point row after the turn they were forked from.

use std::collections::HashMap;

use burrow_client::locate;
use burrow_client::selection::{self, SelectionError};
use burrow_client::view::{self, HighlightKind};
use burrow_protocol::{
    ClientMsg, DeltaKind, Message, MessageKind, PermissionRequest, Role, Thread, ThreadState,
};
use rune::tok::{self, type_};
use rune::{
    Cursor, Cx, El, ElementInfo, ScrollPos, ScrollSpec, SelectionChange, Tx, col, el, row, text,
    text_input,
};
use rune_kit::markdown::{Highlight, Markdown, MarkdownStyle};
use serde_json::Value;

use super::{button, dot, link, rgb, state_color, thread_color};
use crate::State;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneRole {
    Focused,
    /// The parent, left of a child opened in split layout.
    SplitParent,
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
    let t = tok::theme(dark);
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
        pane = pane.child(
            row()
                .w_full()
                .gap(6.0)
                .padding(8.0)
                .center_y()
                .child(
                    text(label)
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    link("Open", "split-open-parent", dark)
                        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx)),
                )
                .child(
                    link("\u{2715}", "split-close", dark)
                        .on_press(|s: &mut State| s.split_parent = None),
                ),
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
    // A branch pins what it came from above its own conversation (SPEC §6.2).
    if let Some(th) = th
        && let Some(a) = &th.anchor
    {
        let bar = view::thread_rgb(th, dark).map(rgb).unwrap_or(t.separator);
        let pinned = if a.checkpoint {
            let parent = s
                .model
                .thread(&a.parent_id)
                .map(|p| view::label(p, 8))
                .unwrap_or_default();
            text(format!(
                "\u{2442} Checkpoint branch \u{2014} continues from the end of {parent}"
            ))
            .color(t.text_secondary)
            .wrap()
        } else {
            text(a.quote.clone()).color(t.text_secondary).wrap()
        };
        conv = conv.child(
            row()
                .key("pinned-quote")
                .gap(10.0)
                .child(el().w(3.0).h_full().radius(1.5).fill(bar))
                .child(pinned.grow(1.0).min_w(0.0)),
        );
    }
    let hl = view::highlights(&s.model, thread);
    let checkpoints = view::checkpoints(&s.model, thread);
    let tr = s.model.transcript(thread);
    if let Some(tr) = tr {
        for m in &tr.messages {
            let spans = hl.get(&m.uuid).map(Vec::as_slice).unwrap_or(&[]);
            conv = conv.child(message(s, thread, m, spans, dark));
            if let Some(kids) = checkpoints.get(&m.uuid) {
                conv = conv.child(checkpoint_row(s, &m.uuid, kids, dark));
            }
        }
        for l in &tr.live {
            let md = Markdown::new(l.text.clone())
                .streaming(!l.done)
                .selectable(true)
                .render(&MarkdownStyle::neutral(dark));
            let body = if l.kind == DeltaKind::Thinking {
                el().opacity(0.6).child(md)
            } else {
                md
            };
            conv = conv.child(body.key(format!("live-{}", l.live_id)));
        }
        if tr.messages.is_empty() && tr.live.is_empty() {
            let note = if !tr.loaded {
                "Loading\u{2026}"
            } else if th.is_some_and(|t| t.state == ThreadState::Running) {
                "Starting\u{2026}"
            } else {
                "Nothing here yet."
            };
            conv = conv.child(text(note).color(t.text_secondary));
        }
    } else {
        conv = conv.child(text("Loading\u{2026}").color(t.text_secondary));
    }
    if let Some(kids) = checkpoints.get("") {
        conv = conv.child(checkpoint_row(s, "end", kids, dark));
    }
    if let Some(th) = th {
        if let Some(p) = &th.pending {
            conv = conv.child(if p.is_question {
                question_card(s, thread, p, dark)
            } else {
                permission_card(thread, p, dark)
            });
        }
        if th.state == ThreadState::Error {
            conv = conv.child(
                text(format!(
                    "\u{26a0} {}",
                    th.error.as_deref().unwrap_or("The last turn failed.")
                ))
                .font(type_::LABEL)
                .color(state_color(ThreadState::Error, dark))
                .wrap(),
            );
        }
        if th.state == ThreadState::Running && tr.is_some_and(|t| t.live.is_empty()) {
            conv = conv.child(
                text("\u{2026}")
                    .color(t.text_secondary)
                    .looping(rune::LoopSpec::opacity(1.2, 0.0, 0.2, 1.0)),
            );
        }
    }
    // Unread dots at the end of done & unread highlights (SPEC §6.3).
    if let Some(c) = cx.layout(&ckey) {
        for spans in hl.values() {
            for h in spans.iter().filter(|h| h.style.dot) {
                if let Some(r) = cx.layout(&highlight_key(&h.child_id)) {
                    conv = conv.child(
                        dot(rgb(h.style.paint(dark).fill), 7.0)
                            .absolute(r[0] + r[2] - c[0] - 1.0, r[1] - c[1] - 4.0)
                            .key(format!("dot-{}", h.child_id)),
                    );
                }
            }
        }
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

fn message(s: &State, thread: &str, m: &Message, spans: &[view::HighlightSpan], dark: bool) -> El {
    let t = tok::theme(dark);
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
                .collect();
            let md = Markdown::new(m.markdown.clone())
                .selectable(true)
                .highlights(items)
                .render(&MarkdownStyle::neutral(dark))
                .key(md_key(&m.uuid));
            let bubble = if m.role == Role::User {
                el().padding(10.0).radius(8.0).fill(t.card).child(md)
            } else {
                md
            };
            let (uuid, th) = (m.uuid.clone(), thread.to_string());
            let (uuid2, th2) = (m.uuid.clone(), thread.to_string());
            let mut wrap = el().w_full().child(bubble).on_selection_change(
                move |s: &mut State, ch: &SelectionChange, _tx: &mut Tx| {
                    on_selection(s, &th, &uuid, ch)
                },
            );
            if !spans.is_empty() {
                wrap = wrap
                    .on_press_tx(move |s: &mut State, tx: &mut Tx| on_press(s, &th2, &uuid2, tx));
            }
            wrap
        }
        MessageKind::Thinking => text(view::words(&m.markdown, 30))
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary)
            .wrap(),
        MessageKind::ToolUse { .. } => text(format!("\u{2192} {}", m.markdown))
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary)
            .truncate(),
        MessageKind::ToolResult { is_error, .. } => {
            let first = m.markdown.lines().next().unwrap_or("").to_string();
            text(format!(
                "{} {first}",
                if *is_error { "\u{2717}" } else { "\u{2713}" }
            ))
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary)
            .truncate()
        }
        MessageKind::Notice => text(m.markdown.clone())
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary)
            .wrap(),
    }
}

/// Click on a message: if it lands on a highlight, open that thread
/// (SPEC §6.3). Hit-tests the rendered text under the pointer, maps the
/// offset in that text element back to the Markdown source, and looks the
/// source offset up among the message's highlights.
fn on_press(s: &mut State, thread: &str, uuid: &str, tx: &mut Tx) {
    let _ = s;
    let Some(p) = tx.press_point() else { return };
    let (x, y) = (p.window_x, p.window_y);
    let key = md_key(uuid);
    let (thread, uuid) = (thread.to_string(), uuid.to_string());
    tx.read_elements(move |s: &mut State, els: &[ElementInfo], tx: &mut Tx| {
        let inside = |r: [f32; 4]| x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3];
        let under: Vec<&ElementInfo> = els
            .iter()
            .filter(|e| !e.exiting && e.path.contains(&key) && inside(e.rect))
            .collect();
        // Rune draws each highlight line as a mark element keyed by the
        // highlight's key: that names the child directly.
        if let Some(child) = under
            .iter()
            .filter_map(|e| e.key.as_deref()?.strip_prefix("hl-"))
            .find(|c| s.model.thread(c).is_some())
        {
            let child = child.to_string();
            s.open_child(&child, tx);
            return;
        }
        // Otherwise hit-test the text and look the source offset up.
        let Some(hit) = under
            .iter()
            .filter(|e| e.text.is_some() && !e.path.contains("#mark"))
            .max_by_key(|e| e.path.len())
        else {
            return;
        };
        let (path, el_text) = (hit.path.clone(), hit.text.clone().unwrap_or_default());
        tx.text_offset_at(
            path.clone(),
            x,
            y,
            move |s: &mut State, off, tx: &mut Tx| {
                let Some(off) = off else { return };
                let Some(src) = s
                    .model
                    .transcript(&thread)
                    .and_then(|t| t.message(&uuid))
                    .map(|m| m.markdown.clone())
                else {
                    return;
                };
                let hint = locate::block_index_from_path(&path, &key)
                    .and_then(|i| locate::top_level_blocks(&src).get(i).map(|r| r.start));
                let Some(at) = locate::locate_point(&src, &el_text, off, hint) else {
                    return;
                };
                if let Some(child) = view::highlight_at(&s.model, &thread, &uuid, at) {
                    s.open_child(&child, tx);
                }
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
        return;
    };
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

/// Branch point after a turn: one chip per checkpoint branch forked there.
fn checkpoint_row(s: &State, after: &str, kids: &[Thread], dark: bool) -> El {
    let t = tok::theme(dark);
    let mut chips = row().gap(6.0).flex_wrap().grow(1.0).min_w(0.0);
    for k in kids {
        let style = view::HighlightStyle::for_thread(k);
        let mut c = thread_color(k, dark);
        if style.kind == HighlightKind::Running {
            c = c.alpha(pulse_alpha(1.0, s.pulse).min(1.0));
        }
        let id = k.id.clone();
        let flash = flashing(s, &k.id);
        let mut chip = row()
            .key(highlight_key(&k.id))
            .gap(6.0)
            .padding(6.0)
            .radius(12.0)
            .center_y()
            .border(1.0, if flash { c } else { t.card_border })
            .fill(if flash { c.alpha(0.25) } else { t.card })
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
                    .font(type_::LABEL)
                    .color(t.text)
                    .truncate(),
            );
        if style.kind == HighlightKind::NeedsInput {
            chip = chip.child(
                text("needs input")
                    .font(type_::MONO_CAPTION)
                    .color(t.text_secondary),
            );
        }
        if style.dot {
            chip = chip.child(dot(c, 6.0));
        }
        chips = chips.child(chip);
    }
    row()
        .key(format!("checkpoints-{after}"))
        .w_full()
        .gap(8.0)
        .center_y()
        .child(text("\u{2442}").font(type_::TITLE).color(t.text_secondary))
        .child(chips)
}

fn permission_card(thread: &str, p: &PermissionRequest, dark: bool) -> El {
    let t = tok::theme(dark);
    let (a, d) = (thread.to_string(), thread.to_string());
    let (ida, idd) = (p.id.clone(), p.id.clone());
    col()
        .key("permission")
        .gap(8.0)
        .padding(12.0)
        .radius(8.0)
        .border(1.0, t.card_border)
        .child(text(format!("Allow {}?", p.summary)).color(t.text).wrap())
        .child(
            row()
                .gap(8.0)
                .child(
                    button("Allow", "perm-allow", dark).on_press(move |s: &mut State| {
                        s.send(ClientMsg::AnswerPermission {
                            thread: a.clone(),
                            req_id: ida.clone(),
                            allow: true,
                            updated_input: None,
                            message: None,
                        });
                    }),
                )
                .child(
                    button("Deny", "perm-deny", dark).on_press(move |s: &mut State| {
                        s.send(ClientMsg::AnswerPermission {
                            thread: d.clone(),
                            req_id: idd.clone(),
                            allow: false,
                            updated_input: None,
                            message: None,
                        });
                    }),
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
    let t = tok::theme(dark);
    let mut card = col()
        .key("question")
        .gap(10.0)
        .padding(12.0)
        .radius(8.0)
        .border(1.0, t.card_border);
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
                    .font(type_::SECTION)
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
                    .font(type_::MONO_CAPTION)
                    .color(t.text_secondary)
                    .wrap(),
            );
        }
        block = block.child(
            text_input(&s.other[i], type_::BODY)
                .key(format!("q{i}-other"))
                .label("Other answer")
                .placeholder("Other\u{2026}", t.text_secondary)
                .w_full()
                .padding(6.0)
                .radius(6.0)
                .border(1.0, t.card_border)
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
    let mut submit = button("Answer", "q-submit", dark);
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
