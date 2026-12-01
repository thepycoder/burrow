//! Views. Layout follows SPEC §6.1:
//!
//! ```text
//! ┌ left bar ┬ breadcrumb ─────────── Up ┬ right bar ┐
//! │ ACTIVE   │ conversation (highlights) │ cards     │
//! │ TREES    ├───────────────────────────┤           │
//! │ + New    │ composer                  │           │
//! └──────────┴───────────────────────────┴───────────┘
//! ```
//!
//! Known gaps (see HANDOFF.md): highlight click hit-testing, running pulse
//! animation, unread dot, split child layout, right-bar scroll sync, sound,
//! new-session directory picker, import browser, settings page, mobile.

use burrow_client::locate;
use burrow_client::selection::{self, SelectionError};
use burrow_client::view::{self, HighlightKind, HighlightStyle, Swatch};
use burrow_protocol::{ClientMsg, DeltaKind, Message, MessageKind, Role, ThreadState};
use rune::tok::{self, type_};
use rune::{Color, Cx, El, ScrollSpec, SelectionChange, Tx, col, el, row, text, text_input};
use rune_kit::markdown::{Highlight, Markdown};

use crate::State;

const LEFT_W: f32 = 250.0;
const RIGHT_W: f32 = 290.0;

pub fn highlight_key(child: &str) -> String {
    format!("hl-{child}")
}

fn md_key(uuid: &str) -> String {
    format!("md-{uuid}")
}

fn rgb(c: u32) -> Color {
    rune::color::hex(&format!("#{c:06x}")).unwrap_or(Color {
        r: 0.5,
        g: 0.5,
        b: 0.5,
        a: 1.0,
    })
}

fn swatch_color(style: &HighlightStyle, dark: bool) -> Color {
    rgb(style.paint(dark).fill)
}

fn dot(c: Color, size: f32) -> El {
    el().size(size, size).radius(size / 2.0).fill(c)
}

pub fn root(s: &State, cx: &mut Cx<State>) -> El {
    let dark = s.model.dark();
    let t = tok::theme(dark);
    let mut main = row().w_full().h_full().fill(t.bg);
    if s.left_open {
        main = main.child(left_bar(s, dark));
    }
    main = main.child(center(s, cx, dark)).child(right_bar(s, dark));
    let mut root = el().key("root").w_full().h_full().child(main);
    if let Some(tb) = branch_toolbar(s, cx, dark) {
        root = root.child(tb);
    }
    root
}

// ---------------------------------------------------------------- left bar

fn section(label: &str, dark: bool) -> El {
    let t = tok::theme(dark);
    text(label.to_string())
        .font(type_::SECTION)
        .color(t.text_secondary)
}

fn left_bar(s: &State, dark: bool) -> El {
    let t = tok::theme(dark);
    let mut c = col()
        .key("left-bar")
        .w(LEFT_W)
        .h_full()
        .min_h(0.0)
        .padding(12.0)
        .gap(6.0)
        .fill(t.card);

    c = c.child(section("ACTIVE", dark));
    for r in view::active_rows(&s.model) {
        let color = match &r.swatch {
            Swatch::Color(k) => rgb(burrow_protocol::palette::swatch(k)
                .map(|sw| if dark { sw.dark } else { sw.light })
                .unwrap_or(0x888888)),
            Swatch::State(ThreadState::Error) => rgb(burrow_protocol::palette::ERROR_DARK),
            Swatch::State(_) => rgb(burrow_protocol::palette::PENDING_DARK),
        };
        let id = r.thread_id.clone();
        c = c.child(
            row()
                .key(format!("active-{}", r.thread_id))
                .gap(8.0)
                .center_y()
                .child(dot(color, 8.0))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .child(
                            text(r.label.clone())
                                .font(type_::LABEL)
                                .color(t.text)
                                .truncate(),
                        )
                        .child(
                            text(r.tree_title.clone())
                                .font(type_::MONO_CAPTION)
                                .color(t.text_secondary)
                                .truncate(),
                        ),
                )
                // SPEC §6.5: open the *parent* at the highlight, with a flash.
                .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                    let target = s.nav.open_from_active(&s.model, &id);
                    s.go(target, tx);
                }),
        );
    }

    c = c.child(el().h(10.0)).child(section("TREES", dark));
    for tree in view::trees(&s.model) {
        c = c.child(tree_row(&tree, 0, dark));
    }
    c.child(el().grow(1.0)).child(
        text("+ New session")
            .font(type_::LABEL)
            .color(t.text_secondary)
            .key("new-session"),
        // TODO(UI): directory picker from Claude Code's project list
        // (ListImportable gives cwds) + NewSession.
    )
}

fn tree_row(node: &view::TreeNode, depth: usize, dark: bool) -> El {
    let t = tok::theme(dark);
    let th = &node.thread;
    let label = match &th.anchor {
        Some(a) => format!("\u{201c}{}\u{201d}", view::words(&a.quote, 5)),
        None => th.title.clone().unwrap_or_else(|| "Untitled".into()),
    };
    let marker = if node.any_needs_input {
        el().size(8.0, 8.0).radius(4.0).border(1.5, t.text)
    } else if node.any_running {
        dot(rgb(burrow_protocol::palette::PENDING_DARK), 8.0) // TODO(UI): pulse
    } else {
        dot(
            view::thread_rgb(th, dark).map(rgb).unwrap_or(t.separator),
            8.0,
        )
    };
    let id = th.id.clone();
    let mut c = col().child(
        row()
            .key(format!("tree-{}", th.id))
            .gap(8.0)
            .center_y()
            .child(el().w(depth as f32 * 14.0))
            .child(marker)
            .child(
                text(label)
                    .font(if depth == 0 {
                        type_::TITLE
                    } else {
                        type_::LABEL
                    })
                    .color(t.text)
                    .truncate(),
            )
            .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                let target = s.nav.open(&s.model, &id);
                s.go(target, tx);
            }),
    );
    // TODO(UI): collapsed by default with a disclosure toggle (SPEC §6.5).
    for ch in &node.children {
        c = c.child(tree_row(ch, depth + 1, dark));
    }
    c
}

// ---------------------------------------------------------------- centre

fn center(s: &State, cx: &mut Cx<State>, dark: bool) -> El {
    let t = tok::theme(dark);
    let mut c = col().key("center").grow(1.0).h_full().min_h(0.0);
    let Some(focus) = s.focused().map(str::to_string) else {
        return c.center().child(
            text(if s.status.is_empty() {
                "No thread open".to_string()
            } else {
                s.status.clone()
            })
            .color(t.text_secondary),
        );
    };
    c = c.child(breadcrumb(s, &focus, dark));

    let mut conv = col().key("conversation").w_full().gap(14.0).padding(20.0);
    // A branch pins its quote above the conversation (SPEC §6.2).
    if let Some(a) = s.model.thread(&focus).and_then(|t| t.anchor.clone()) {
        let bar = s
            .model
            .thread(&focus)
            .and_then(|t| view::thread_rgb(t, dark))
            .map(rgb)
            .unwrap_or(t.separator);
        conv = conv.child(
            row()
                .gap(10.0)
                .child(el().w(3.0).h_full().fill(bar))
                .child(text(a.quote).color(t.text_secondary)),
        );
    }
    let hl = view::highlights(&s.model, &focus);
    if let Some(tr) = s.model.transcript(&focus) {
        for m in &tr.messages {
            conv = conv.child(message(
                s,
                &focus,
                m,
                hl.get(&m.uuid).map(Vec::as_slice).unwrap_or(&[]),
                dark,
            ));
        }
        for l in &tr.live {
            let md = Markdown::new(l.text.clone())
                .streaming(!l.done)
                .selectable(true)
                .render(&rune_kit::markdown::MarkdownStyle::neutral(dark));
            let body = if l.kind == DeltaKind::Thinking {
                el().opacity(0.6).child(md)
            } else {
                md
            };
            conv = conv.child(body.key(format!("live-{}", l.live_id)));
        }
    }
    if let Some(p) = s.model.thread(&focus).and_then(|t| t.pending.clone()) {
        conv = conv.child(permission_card(&focus, &p, dark));
    }
    c = c.child(
        el().grow(1.0)
            .min_h(0.0)
            .w_full()
            .scroll(ScrollSpec::stick_bottom())
            .key("conv-scroll")
            .child(conv),
    );
    let _ = cx;
    c.child(composer(s, &focus, dark))
}

fn breadcrumb(s: &State, focus: &str, dark: bool) -> El {
    let t = tok::theme(dark);
    let mut r = row()
        .key("breadcrumb")
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .center_y();
    for (i, cr) in view::breadcrumb(&s.model, focus).into_iter().enumerate() {
        if i > 0 {
            r = r.child(text("\u{25b8}").color(t.text_secondary));
        }
        let color = cr
            .color
            .as_deref()
            .and_then(burrow_protocol::palette::swatch)
            .map(|sw| rgb(if dark { sw.dark } else { sw.light }));
        let id = cr.thread_id.clone();
        let mut crumb =
            row()
                .gap(4.0)
                .center_y()
                .shrink()
                .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                    let target = s.nav.open(&s.model, &id);
                    s.go(target, tx);
                });
        if let Some(c) = color {
            crumb = crumb.child(dot(c, 6.0));
        }
        r = r.child(crumb.child(text(cr.label).font(type_::LABEL).color(t.text).truncate()));
    }
    r = r.child(el().grow(1.0));
    if s.model.thread(focus).is_some_and(|t| t.parent_id.is_some()) {
        let n = view::unread_descendants(&s.model, focus);
        let label = if n > 0 {
            format!("\u{2191} Up ({n})")
        } else {
            "\u{2191} Up".into()
        };
        r = r.child(
            text(label)
                .font(type_::LABEL)
                .color(t.text)
                .key("up")
                .on_press_tx(|s: &mut State, tx: &mut Tx| {
                    if let Some(target) = s.nav.up(&s.model) {
                        s.go(target, tx);
                    }
                }),
        );
        let child = focus.to_string();
        r = r.child(
            text("Bring back")
                .font(type_::LABEL)
                .color(t.text)
                .key("bring-back")
                .on_press(move |s: &mut State| {
                    s.send(ClientMsg::BringBack {
                        thread: child.clone(),
                    });
                }),
        );
    }
    r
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
                    let flashing = s.flash.as_ref().is_some_and(|(c, at)| {
                        *c == h.child_id
                            && rune::time::now().duration_since(*at)
                                < std::time::Duration::from_millis(1200)
                    });
                    let alpha = if flashing {
                        0.6
                    } else {
                        p.fill_alpha as f32 / 255.0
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
                .render(&rune_kit::markdown::MarkdownStyle::neutral(dark))
                .key(md_key(&m.uuid));
            let uuid = m.uuid.clone();
            let thread = thread.to_string();
            let bubble = if m.role == Role::User {
                el().padding(10.0).radius(8.0).fill(t.card).child(md)
            } else {
                md
            };
            el().w_full().child(bubble).on_selection_change(
                move |s: &mut State, ch: &SelectionChange, _tx: &mut Tx| {
                    on_selection(s, &thread, &uuid, ch)
                },
            )
        }
        MessageKind::Thinking => text(view::words(&m.markdown, 30))
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary),
        MessageKind::ToolUse { .. } => text(format!("\u{2192} {}", m.markdown))
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary),
        MessageKind::ToolResult { is_error, .. } => {
            let first = m.markdown.lines().next().unwrap_or("").to_string();
            text(format!(
                "{} {first}",
                if *is_error { "\u{2717}" } else { "\u{2713}" }
            ))
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary)
        }
        MessageKind::Notice => text(m.markdown.clone())
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary),
    }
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

fn branch_toolbar(s: &State, cx: &mut Cx<State>, dark: bool) -> Option<El> {
    s.selection.as_ref()?;
    let t = tok::theme(dark);
    let rects = cx.selection_rects();
    let last = rects.last()?;
    let (x, y) = (last[0] + last[2] / 2.0 - 80.0, last[1] + last[3] + 6.0);
    let button = |label: &str, key: &str| {
        text(label.to_string())
            .font(type_::LABEL)
            .color(t.text)
            .padding(6.0)
            .radius(6.0)
            .fill(t.card)
            .border(1.0, t.card_border)
            .key(key.to_string())
    };
    Some(
        row()
            .key("branch-toolbar")
            .gap(6.0)
            .absolute(x.max(4.0), y)
            .keeps_text_selection()
            .child(button("Branch", "branch-btn").on_press(|s: &mut State| s.start_branch()))
            .child(button("Explain this", "explain-btn").on_press(|s: &mut State| s.explain())),
    )
}

fn permission_card(thread: &str, p: &burrow_protocol::PermissionRequest, dark: bool) -> El {
    let t = tok::theme(dark);
    let (a, d) = (thread.to_string(), thread.to_string());
    let (ida, idd) = (p.id.clone(), p.id.clone());
    // TODO(UI): AskUserQuestion (`p.is_question`) needs a question form that
    // answers with `updated_input`.
    col()
        .key("permission")
        .gap(8.0)
        .padding(12.0)
        .radius(8.0)
        .border(1.0, t.card_border)
        .child(text(format!("Allow {}?", p.summary)).color(t.text))
        .child(
            row()
                .gap(8.0)
                .child(
                    text("Allow")
                        .padding(6.0)
                        .fill(t.card)
                        .on_press(move |s: &mut State| {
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
                    text("Deny")
                        .padding(6.0)
                        .fill(t.card)
                        .on_press(move |s: &mut State| {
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

fn composer(s: &State, focus: &str, dark: bool) -> El {
    let t = tok::theme(dark);
    let mut c = col().key("composer").w_full().gap(6.0).padding(12.0);
    if let Some(b) = &s.branch {
        c = c.child(
            text(format!(
                "Branch from \u{201c}{}\u{201d}",
                view::words(&b.selection.quote, 12)
            ))
            .font(type_::LABEL)
            .color(t.text_secondary),
        );
    }
    for chip in s.model.chips.get(focus).into_iter().flatten() {
        let body = chip.to_text();
        c = c.child(
            text(view::words(&body, 20))
                .font(type_::LABEL)
                .color(t.text)
                .padding(6.0)
                .radius(6.0)
                .fill(t.card)
                .on_press(move |s: &mut State| {
                    // Insert the bring-back summary into the composer (editable, not sent).
                    let mut txt = s.composer.text.clone();
                    if !txt.is_empty() {
                        txt.push_str("\n\n");
                    }
                    txt.push_str(&body);
                    s.composer = rune::TextEdit::new(txt);
                }),
        );
    }
    if let Some(h) = s.selection_hint {
        c = c.child(text(h).font(type_::MONO_CAPTION).color(t.text_secondary));
    }
    let busy = s.model.thread(focus).is_some_and(|t| t.state.is_busy());
    let input = text_input(&s.composer, type_::BODY)
        .key("composer-input")
        .label("Message")
        .w_full()
        .on_edit(|s: &mut State| &mut s.composer)
        .on_submit(|s: &mut State, tx: &mut Tx| s.submit(tx));
    let mut controls = row().gap(8.0).child(el().grow(1.0));
    if busy {
        let id = focus.to_string();
        controls = controls.child(
            text("Interrupt")
                .font(type_::LABEL)
                .color(t.text)
                .key("interrupt")
                .on_press(move |s: &mut State| {
                    s.send(ClientMsg::Interrupt { thread: id.clone() });
                }),
        );
    }
    c.child(
        el().padding(8.0)
            .radius(8.0)
            .border(1.0, t.card_border)
            .child(input),
    )
    .child(controls)
}

// ---------------------------------------------------------------- right bar

fn right_bar(s: &State, dark: bool) -> El {
    let t = tok::theme(dark);
    let mut c = col()
        .key("right-bar")
        .w(RIGHT_W)
        .h_full()
        .min_h(0.0)
        .padding(12.0)
        .gap(10.0)
        .fill(t.card);
    let Some(focus) = s.focused() else { return c };
    // TODO(UI): sync scrolling with the conversation (view::right_bar_offset,
    // docs/RUNE-NOTES.md §4 "Right-bar sync").
    for card in view::right_bar_cards(&s.model, focus) {
        let color = swatch_color(&card.style, dark);
        let id = card.child_id.clone();
        let state_label = match card.style.kind {
            HighlightKind::Running => "running",
            HighlightKind::NeedsInput => "needs input",
            HighlightKind::Error => "error",
            HighlightKind::Done if card.style.dot => "new",
            HighlightKind::Done => "",
        };
        let mut body = col()
            .gap(4.0)
            .grow(1.0)
            .min_w(0.0)
            .child(
                text(card.question.clone())
                    .font(type_::LABEL)
                    .color(t.text)
                    .wrap(),
            )
            .child(
                text(state_label)
                    .font(type_::MONO_CAPTION)
                    .color(t.text_secondary),
            );
        if let Some(a) = &card.answer_line {
            body = body.child(
                text(a.clone())
                    .font(type_::MONO_CAPTION)
                    .color(t.text_secondary)
                    .truncate(),
            );
        }
        c = c.child(
            row()
                .key(format!("card-{}", card.child_id))
                .gap(8.0)
                .padding(8.0)
                .radius(8.0)
                .border(1.0, t.card_border)
                .child(el().w(4.0).h(36.0).radius(2.0).fill(color))
                .child(body)
                .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                    let target = s.nav.open_child(&s.model, &id, true);
                    s.go(target, tx);
                }),
        );
    }
    c
}
