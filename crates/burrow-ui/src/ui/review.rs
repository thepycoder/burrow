//! The review window (REVIEW-SPEC §8.1):
//!
//! ```text
//! ┌ header: title, source, Refresh · Editor · Export ┬ path · Before|After|Diff · Viewed ┐
//! │ files in tour order (viewed, comments, +/−)      │ tour note                          │
//! │ comments                                         │ diff with cards under their lines   │
//! └──────────────────────────────────────────────────┴─────────────────────────────────────┘
//! ```
//!
//! Without a review open it's the picker: the reviews, and a new-review form.

use burrow_protocol::review::{
    Comment, CommentKind, CommentState, DiffFile, ExportTarget, FileStatus, ReviewState, SourceKind,
};
use rune::{
    Color, Cursor, Cx, El, ScrollSpec, TextEdit, Tx, col, el, row, spacer, text, text_input,
};
use rune_kit::diff::{Annotation, DiffView, LineRef, Side as KSide};

use super::theme::{self as th, Theme, ty};
use super::{choice, rgb};
use crate::State;
use crate::review::{Mode, ReviewUi, Text, kside, state_label};

const LEFT: f32 = 320.0;

pub fn root(s: &State, cx: &mut Cx<State>) -> El {
    let dark = s.model.dark_with(cx.system_dark());
    s.review.dark.set(dark);
    let t = th::theme(dark);
    let body = match &s.review.current {
        Some(_) => review(s, &t),
        None => picker(s, &t),
    };
    let mut root = el()
        .key("root")
        .w_full()
        .h_full()
        .fill(t.app)
        .child(body)
        .on_key_preview(|s: &mut State, ev: &rune::KeyEvent, tx: &mut Tx| s.review_key(ev, tx))
        .on_window_focus(|s: &mut State, focused: bool, _tx: &mut Tx| s.report_focus(focused));
    if let Some(err) = &s.error {
        root = root.child(error_toast(err, &t));
    }
    if s.review.finder.is_some() {
        root = root.child(finder(s, &t));
    }
    root
}

fn error_toast(msg: &str, t: &Theme) -> El {
    row()
        .key("review-error")
        .absolute(16.0, 16.0)
        .max_w(520.0)
        .gap(10.0)
        .padding(10.0)
        .px(14.0)
        .radius(10.0)
        .fill(t.card)
        .border(1.0, t.danger)
        .center_y()
        .child(
            text(msg.to_string())
                .font(ty::UI)
                .color(t.text)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            th::ghost("Dismiss", None, "review-error-x", t)
                .on_press(|s: &mut State| s.error = None),
        )
}

// ------------------------------------------------------------- review

fn review(s: &State, t: &Theme) -> El {
    row()
        .w_full()
        .h_full()
        .child(left(s, t))
        .child(el().w(1.0).h_full().fill(t.separator))
        .child(centre(s, t))
}

fn section(label: &str, t: &Theme) -> El {
    text(label.to_string())
        .font(ty::SECTION)
        .color(t.text_secondary)
        .padding(4.0)
        .px(14.0)
}

fn left(s: &State, t: &Theme) -> El {
    let r = s.review.current.as_ref().expect("a review");
    let mut head = col().w_full().gap(6.0).padding(14.0);
    head = head.child(
        row()
            .w_full()
            .gap(6.0)
            .center_y()
            .child(
                th::ghost("\u{2190}", None, "review-back", t)
                    .label("All reviews")
                    .on_press_tx(|s: &mut State, tx: &mut Tx| s.leave_review(tx)),
            )
            .child(
                text(r.title.clone())
                    .font(ty::TITLE)
                    .color(t.text)
                    .wrap()
                    .grow(1.0)
                    .min_w(0.0),
            ),
    );
    let src = match r.source_kind {
        SourceKind::Uncommitted => format!("uncommitted changes · {}", r.short_head()),
        _ => format!(
            "{} \u{2192} {} · {}",
            r.source_ref,
            r.target_ref,
            r.short_head()
        ),
    };
    head = head.child(text(src).font(ty::SMALL).color(t.text_secondary).wrap());
    if let Some(u) = &r.pr_url {
        head = head.child(text(u.clone()).font(ty::SMALL).color(t.text3).truncate());
    }
    let mut actions = row().gap(4.0).center_y();
    actions = actions
        .child(th::secondary("Refresh", None, "review-refresh", t).on_press(State::refresh_review))
        .child(
            th::ghost("Editor", None, "review-editor", t)
                .on_press(|s: &mut State| s.open_in_editor(None, None)),
        )
        .child(
            th::ghost("Export", None, "review-export", t)
                .on_press(|s: &mut State| s.review.export_menu = !s.review.export_menu),
        );
    if r.state == ReviewState::Archived {
        actions = actions.child(
            th::ghost("Reopen", None, "review-reopen", t)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.archive_review(false, tx)),
        );
    } else {
        actions = actions.child(
            th::ghost("Archive", None, "review-archive", t)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.archive_review(true, tx)),
        );
    }
    head = head.child(actions);
    if s.review.export_menu {
        head =
            head.child(
                row()
                    .gap(4.0)
                    .child(
                        th::pill("Copy Markdown", None, "export-copy", t)
                            .on_press(|s: &mut State| s.export_review(ExportTarget::Markdown)),
                    )
                    .child(th::pill("Save review.md", None, "export-file", t).on_press(
                        |s: &mut State| s.export_review(ExportTarget::File { path: None }),
                    ))
                    .child(
                        th::pill("New chat thread", None, "export-thread", t)
                            .on_press(|s: &mut State| s.export_review(ExportTarget::NewThread)),
                    ),
            );
    }
    // The digest and the root thread.
    let digest = match (&r.tour, r.no_tour) {
        (Some(_), _) => "Digest ready",
        (None, true) => "Digest without a tour",
        (None, false) => "Digest in progress\u{2026}",
    };
    let root_thread = r.root_thread_id.clone();
    head = head.child(
        row()
            .gap(6.0)
            .center_y()
            .child(text(digest).font(ty::SMALL).color(t.text3))
            .child(
                th::ghost("Open in chat", None, "review-root", t)
                    .on_press(move |s: &mut State| s.focus_thread(&root_thread)),
            ),
    );
    if !r.dirty.is_empty() {
        head = head.child(dirty_box(s, &r.dirty, t));
    }
    let drafts = r.drafts().count();
    if drafts > 0 {
        let label = if drafts == 1 {
            "Send 1 question".to_string()
        } else {
            format!("Send {drafts} questions")
        };
        head = head.child(
            row()
                .gap(8.0)
                .center_y()
                .child(
                    th::primary(&label, None, "review-submit", t)
                        .on_press(|s: &mut State| s.send_drafts(Vec::new())),
                )
                .child(text("Ctrl+Enter").font(ty::SMALL).color(t.text3)),
        );
    }
    if let Some(n) = &s.review.notice {
        head = head.child(
            text(n.clone())
                .font(ty::SMALL)
                .color(t.text_secondary)
                .wrap(),
        );
    }

    let mut files = col().w_full().gap(1.0).px(6.0);
    match &s.review.files {
        None => {
            files = files.child(
                text("Loading the diff\u{2026}")
                    .font(ty::SMALL)
                    .color(t.text3)
                    .px(8.0),
            )
        }
        Some(fs) if fs.is_empty() => {
            files = files.child(text("No changes.").font(ty::SMALL).color(t.text3).px(8.0))
        }
        Some(_) => {
            for f in s.review.ordered() {
                files = files.child(file_row(s, f, t));
            }
        }
    }
    let mut comments = col().w_full().gap(1.0).px(6.0);
    let mut any = false;
    for c in &r.comments {
        any = true;
        comments = comments.child(comment_row(c, t));
    }
    if !any {
        comments = comments.child(
            text("Click a line number's + (or select lines and press c) to ask about the code or note something.")
                .font(ty::SMALL)
                .color(t.text3)
                .wrap()
                .px(8.0),
        );
    }
    let viewed = s
        .review
        .files
        .as_ref()
        .map(|fs| {
            (
                fs.iter().filter(|f| s.review.viewed(&f.path)).count(),
                fs.len(),
            )
        })
        .unwrap_or((0, 0));
    col()
        .key("review-left")
        .w(LEFT)
        .h_full()
        .min_h(0.0)
        .child(head)
        .child(el().h(1.0).w_full().fill(t.separator))
        .child(
            col()
                .key("review-files")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .padding(4.0)
                .child(section(
                    &format!("FILES  {} / {} VIEWED", viewed.0, viewed.1),
                    t,
                ))
                .child(files)
                .child(el().h(10.0))
                .child(section("COMMENTS", t))
                .child(comments)
                .child(el().h(12.0)),
        )
}

fn dirty_box(s: &State, dirty: &[String], t: &Theme) -> El {
    let n = dirty.len();
    let mut b = col()
        .w_full()
        .gap(6.0)
        .padding(10.0)
        .radius(8.0)
        .fill(t.danger.alpha(0.12))
        .border(1.0, t.danger)
        .child(
            text(format!(
                "{n} file{} changed in the review's code. The agent should only read it; Refresh and Ask are blocked until it's put back.",
                if n == 1 { "" } else { "s" }
            ))
            .font(ty::SMALL)
            .color(t.text)
            .wrap(),
        )
        .child(
            row()
                .gap(4.0)
                .child(
                    th::ghost(if s.review.show_dirty { "Hide" } else { "Show" }, None, "dirty-show", t)
                        .on_press(|s: &mut State| s.review.show_dirty = !s.review.show_dirty),
                )
                .child(th::secondary("Discard changes", None, "dirty-discard", t).on_press(State::discard_dirty)),
        );
    if s.review.show_dirty {
        for p in dirty.iter().take(30) {
            b = b.child(
                text(p.clone())
                    .font(ty::MONO)
                    .color(t.text_secondary)
                    .truncate(),
            );
        }
    }
    b
}

fn file_row(s: &State, f: &DiffFile, t: &Theme) -> El {
    let path = f.path.clone();
    let current = s.review.file.as_deref() == Some(f.path.as_str());
    let viewed = s.review.viewed(&f.path);
    let (dir, name) = match f.path.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n.to_string()),
        None => (String::new(), f.path.clone()),
    };
    let n_comments = s.review.comments_on(&f.path).count();
    let p2 = path.clone();
    let check = el()
        .key(format!("viewed-{path}"))
        .size(15.0, 15.0)
        .radius(4.0)
        .border(1.0, if viewed { t.accent } else { t.card_border })
        .fill(if viewed { t.accent } else { t.raised })
        .center()
        .cursor(Cursor::Pointer)
        .role("checkbox")
        .checked(viewed)
        .label(format!("Viewed: {}", f.path))
        .on_press(move |s: &mut State| s.toggle_viewed(&p2))
        .children(viewed.then(|| text("\u{2713}").font(ty::SMALL).color(t.on_accent)));
    let status = match f.status {
        FileStatus::Added => "A",
        FileStatus::Deleted => "D",
        FileStatus::Renamed => "R",
        FileStatus::Modified => "M",
    };
    let mut r = row()
        .key(format!("file-{path}"))
        .w_full()
        .gap(8.0)
        .padding(5.0)
        .px(8.0)
        .radius(7.0)
        .center_y()
        .cursor(Cursor::Pointer)
        .role("button")
        .label(f.path.clone())
        .hover_fill(t.hover)
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.show_file(&path, tx))
        .child(check)
        .child(text(status).font(ty::MONO).color(t.text3))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(name)
                        .font(if current { ty::UI_STRONG } else { ty::UI })
                        .color(if viewed { t.text_secondary } else { t.text })
                        .truncate(),
                )
                .children(
                    (!dir.is_empty()).then(|| text(dir).font(ty::SMALL).color(t.text3).truncate()),
                ),
        );
    if n_comments > 0 {
        r = r.child(
            text(format!("\u{25cf} {n_comments}"))
                .font(ty::SMALL)
                .color(t.accent),
        );
    }
    r = r.child(
        row()
            .gap(4.0)
            .child(
                text(format!("+{}", f.additions))
                    .font(ty::SMALL)
                    .color(added(t)),
            )
            .child(
                text(format!("\u{2212}{}", f.deletions))
                    .font(ty::SMALL)
                    .color(removed(t)),
            ),
    );
    if current {
        r = r.fill(t.raised);
    }
    r
}

fn added(t: &Theme) -> Color {
    rgb(if t.dark { 0x6cc070 } else { 0x2f8a3a })
}

fn removed(t: &Theme) -> Color {
    rgb(if t.dark { 0xe0706a } else { 0xc0392b })
}

fn comment_row(c: &Comment, t: &Theme) -> El {
    let id = c.id.clone();
    let loc = if c.line_start == c.line_end {
        format!("{}:{}", c.path, c.line_start)
    } else {
        format!("{}:{}-{}", c.path, c.line_start, c.line_end)
    };
    let label = state_label(c);
    row()
        .key(format!("crow-{}", c.id))
        .w_full()
        .gap(8.0)
        .padding(5.0)
        .px(8.0)
        .radius(7.0)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(format!("{loc}: {}", c.body))
        .hover_fill(t.hover)
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.go_to_comment(&id, tx))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(text(loc).font(ty::MONO).color(t.text_secondary).truncate())
                .child(
                    text(one_line(&c.body, 90))
                        .font(ty::SMALL)
                        .color(t.text)
                        .truncate(),
                ),
        )
        .child(text(label).font(ty::SMALL).color(state_color(c, t)))
}

fn state_color(c: &Comment, t: &Theme) -> Color {
    match (c.kind, c.state) {
        (_, CommentState::Outdated) => t.text3,
        (CommentKind::Note, _) => t.text_secondary,
        (CommentKind::Ask, CommentState::Draft) => t.text_secondary,
        (CommentKind::Ask, CommentState::Sent) => t.accent,
        (CommentKind::Ask, CommentState::Answered) => added(t),
    }
}

fn one_line(s: &str, n: usize) -> String {
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > n {
        format!("{}\u{2026}", s.chars().take(n - 1).collect::<String>())
    } else {
        s
    }
}

// ------------------------------------------------------------- centre

fn centre(s: &State, t: &Theme) -> El {
    let mut c = col()
        .key("review-centre")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(t.bg);
    let Some(path) = s.review.file.clone() else {
        return c.child(
            el().grow(1.0).w_full().center().child(
                text(if s.review.files.is_none() {
                    "Loading\u{2026}"
                } else {
                    "No file to show."
                })
                .font(ty::UI)
                .color(t.text3),
            ),
        );
    };
    let entry = s.review.entry(&path).cloned();
    let mode = s.review.effective_mode();
    c = c.child(top_bar(s, &path, entry.as_ref(), mode, t));
    if let Some(note) = s.review.tour_note(&path) {
        c = c.child(
            row()
                .w_full()
                .gap(8.0)
                .padding(10.0)
                .px(16.0)
                .fill(t.accent_soft())
                .child(text("Tour").font(ty::UI_STRONG).color(t.accent))
                .child(
                    text(note.to_string())
                        .font(ty::UI)
                        .color(t.text)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    if mode != Mode::Diff && entry.is_some() {
        let side = if mode == Mode::Before {
            burrow_protocol::review::Side::Old
        } else {
            burrow_protocol::review::Side::New
        };
        let ranges = s.review.changed_ranges(side);
        if !ranges.is_empty() {
            let mut chips = row()
                .w_full()
                .gap(4.0)
                .padding(6.0)
                .px(16.0)
                .center_y()
                .child(
                    text(if mode == Mode::Before {
                        "Removed or changed:"
                    } else {
                        "Added or changed:"
                    })
                    .font(ty::SMALL)
                    .color(t.text_secondary),
                );
            for (a, b) in ranges.into_iter().take(24) {
                let label = if a == b {
                    format!("{a}")
                } else {
                    format!("{a}\u{2013}{b}")
                };
                chips = chips.child(th::pill(&label, None, format!("chg-{a}"), t).on_press_tx(
                    move |s: &mut State, tx: &mut Tx| {
                        s.review
                            .diff
                            .scroll_to_line(0, LineRef::new(kside(side), a), tx)
                    },
                ));
            }
            c = c.child(chips);
        }
    }
    c.child(body(s, &path, entry.as_ref(), mode, t))
}

fn top_bar(s: &State, path: &str, entry: Option<&DiffFile>, mode: Mode, t: &Theme) -> El {
    let title = match entry {
        Some(e) if e.status == FileStatus::Renamed => {
            format!(
                "{} \u{2192} {}",
                e.old_path.as_deref().unwrap_or("?"),
                e.path
            )
        }
        _ => path.to_string(),
    };
    let mut bar = row()
        .w_full()
        .gap(8.0)
        .padding(8.0)
        .px(14.0)
        .center_y()
        .fill(t.app)
        .child(
            text(title)
                .font(ty::MONO)
                .color(t.text)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if entry.is_none() {
        bar = bar.child(text("not in the change").font(ty::SMALL).color(t.text3));
    } else {
        for (m, label, key) in [
            (Mode::Before, "Before", "1"),
            (Mode::After, "After", "2"),
            (Mode::Diff, "Diff", "3"),
        ] {
            bar = bar.child(
                choice(label, format!("mode-{key}"), mode == m, t.dark)
                    .on_press_tx(move |s: &mut State, tx: &mut Tx| s.set_mode(m, tx)),
            );
        }
        let p = path.to_string();
        let viewed = s.review.viewed(path);
        let label = if viewed { "\u{2713} Viewed" } else { "Viewed" };
        let b = if viewed {
            th::secondary(label, None, "toggle-viewed", t)
        } else {
            th::ghost(label, None, "toggle-viewed", t)
        };
        bar = bar.child(
            b.role("switch")
                .checked(viewed)
                .on_press(move |s: &mut State| s.toggle_viewed(&p)),
        );
    }
    let p = path.to_string();
    bar.child(
        th::ghost("Open in editor", None, "file-editor", t)
            .on_press(move |s: &mut State| s.open_in_editor(Some(&p), None)),
    )
}

fn body(s: &State, path: &str, entry: Option<&DiffFile>, mode: Mode, t: &Theme) -> El {
    let stub = |msg: String| -> El {
        let p = path.to_string();
        col()
            .grow(1.0)
            .w_full()
            .center()
            .gap(10.0)
            .child(text(msg).font(ty::UI).color(t.text_secondary))
            .child(
                th::secondary("Open in editor", None, "stub-editor", t)
                    .on_press(move |s: &mut State| s.open_in_editor(Some(&p), None)),
            )
    };
    if mode == Mode::Diff
        && let Some(e) = entry
    {
        if e.binary {
            return stub("Binary file.".into());
        }
        if e.too_large {
            return stub("This diff is too large to show.".into());
        }
    }
    if s.review.diff.files().is_empty() {
        let side = match mode {
            Mode::Before => burrow_protocol::review::Side::Old,
            _ => burrow_protocol::review::Side::New,
        };
        let side_path = match entry {
            Some(e) => ReviewUi::side_path(e, side),
            None => Some(path.to_string()),
        };
        let msg = match side_path.as_deref().and_then(|p| s.review.text(p, side)) {
            _ if side_path.is_none() => match mode {
                Mode::Before => "The file doesn't exist before the change.",
                _ => "The file is deleted by the change.",
            },
            Some(Text::Missing) => "The file doesn't exist here.",
            Some(Text::Binary) => "Binary file.",
            Some(Text::Ready(_)) => "The file is empty.",
            _ => "Loading\u{2026}",
        };
        return stub(msg.into());
    }
    let k = th::kit(t);
    let mode_now = mode;
    DiffView::new(
        |s: &State| &s.review.diff,
        |s: &mut State| &mut s.review.diff,
    )
    .key("review-diff")
    .annotation(|s: &State, a: &Annotation| annotation(s, a))
    .on_comment(|s: &mut State, lines, tx| s.start_comment(lines, tx))
    .comment_filter(move |_, at| match mode_now {
        Mode::Diff => true,
        Mode::Before => at.side == KSide::Old,
        Mode::After => at.side == KSide::New,
    })
    .scroll_bar(true)
    .build(s, &k)
    .grow(1.0)
    .min_h(0.0)
}

// ------------------------------------------------------------- cards

fn annotation(s: &State, a: &Annotation) -> El {
    let t = th::theme(s.review.dark.get());
    let el = if a.id == "compose" {
        compose(s, &t)
    } else {
        match a.id.strip_prefix("c:").and_then(|id| s.review.comment(id)) {
            Some(c) => card(c, &t),
            None => el(),
        }
    };
    el.max_w(760.0).padding(6.0).px(12.0)
}

fn card(c: &Comment, t: &Theme) -> El {
    let id = c.id.clone();
    let kind = match c.kind {
        CommentKind::Ask => "Ask",
        CommentKind::Note => "Note",
    };
    let mut head = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text(kind)
                .font(ty::SMALL)
                .color(if c.kind == CommentKind::Ask {
                    t.accent
                } else {
                    t.text_secondary
                })
                .padding(2.0)
                .px(7.0)
                .radius(999.0)
                .fill(t.raised),
        )
        .children((state_label(c) != "note").then(|| {
            text(state_label(c))
                .font(ty::SMALL)
                .color(state_color(c, t))
        }))
        .child(spacer());
    if c.line_start != c.line_end {
        head = head.child(
            text(format!("lines {}\u{2013}{}", c.line_start, c.line_end))
                .font(ty::SMALL)
                .color(t.text3),
        );
    }
    let mut b = col()
        .key(format!("card-{id}"))
        .w_full()
        .gap(6.0)
        .padding(10.0)
        .px(12.0)
        .radius(10.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(head)
        .child(text(c.body.clone()).font(ty::UI).color(t.text).wrap());
    if let Some(sum) = &c.summary {
        b = b.child(
            row()
                .w_full()
                .gap(6.0)
                .child(text("TL;DR").font(ty::SMALL).color(t.text3))
                .child(
                    text(sum.clone())
                        .font(ty::UI)
                        .color(t.text_secondary)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    let mut actions = row().gap(2.0).center_y();
    if let Some(thread) = c.thread_id.clone() {
        actions = actions.child(
            th::ghost("Open thread", None, format!("open-{id}"), t)
                .on_press(move |s: &mut State| s.focus_thread(&thread)),
        );
    }
    if c.kind == CommentKind::Ask && c.state == CommentState::Draft {
        let i = id.clone();
        actions = actions.child(
            th::ghost("Send", None, format!("send-{id}"), t)
                .on_press(move |s: &mut State| s.send_drafts(vec![i.clone()])),
        );
    }
    if c.kind == CommentKind::Note {
        let i = id.clone();
        actions = actions.child(
            th::ghost("Ask instead", None, format!("ask-{id}"), t)
                .on_press(move |s: &mut State| s.ask_instead(&i)),
        );
    }
    let i = id.clone();
    actions = actions.child(
        th::ghost("Edit", None, format!("edit-{id}"), t)
            .on_press_tx(move |s: &mut State, tx: &mut Tx| s.edit_comment(&i, tx)),
    );
    let (p, line) = (c.path.clone(), c.line_start);
    actions = actions.child(
        th::ghost("Editor", None, format!("ed-{id}"), t)
            .on_press(move |s: &mut State| s.open_in_editor(Some(&p), Some(line))),
    );
    let i = id.clone();
    actions = actions.child(
        th::ghost("Delete", None, format!("del-{id}"), t)
            .on_press(move |s: &mut State| s.delete_comment(&i)),
    );
    b = b.child(actions);
    if let Some(thread) = c.thread_id.clone() {
        b = b
            .cursor(Cursor::Pointer)
            .hover_fill(t.raised)
            .on_press(move |s: &mut State| s.focus_thread(&thread));
    }
    b
}

fn compose(s: &State, t: &Theme) -> El {
    let Some(c) = &s.review.compose else {
        return el();
    };
    let loc = if c.start == c.end {
        format!("line {}", c.start)
    } else {
        format!("lines {}\u{2013}{}", c.start, c.end)
    };
    let mut kinds = row().gap(4.0).center_y();
    if !c.sent {
        for (k, label) in [(CommentKind::Ask, "Ask"), (CommentKind::Note, "Note")] {
            kinds = kinds.child(
                choice(label, format!("kind-{label}"), c.kind == k, t.dark).on_press(
                    move |s: &mut State| {
                        if let Some(c) = &mut s.review.compose {
                            c.kind = k;
                        }
                    },
                ),
            );
        }
    }
    kinds = kinds.child(text(loc).font(ty::SMALL).color(t.text3));
    let placeholder = match c.kind {
        CommentKind::Ask => "Ask about these lines\u{2026}",
        CommentKind::Note => "A note for the review\u{2026}",
    };
    let input = text_input(&c.edit, ty::INPUT)
        .key("review-compose")
        .label("Comment")
        .placeholder(placeholder, t.text3)
        .w_full()
        .padding(8.0)
        .px(10.0)
        .radius(8.0)
        .fill(t.raised)
        .on_edit(compose_edit)
        .on_submit(|s: &mut State, _tx: &mut Tx| s.save_comment(false));
    let mut buttons = row()
        .gap(6.0)
        .center_y()
        .child(spacer())
        .child(th::ghost("Cancel", None, "compose-cancel", t).on_press(State::cancel_comment));
    let save = match (c.kind, c.id.is_some()) {
        (_, true) => "Save",
        (CommentKind::Ask, false) => "Save draft",
        (CommentKind::Note, false) => "Save note",
    };
    buttons = buttons.child(
        th::secondary(save, None, "compose-save", t)
            .on_press(|s: &mut State| s.save_comment(false)),
    );
    if c.kind == CommentKind::Ask && !c.sent {
        buttons = buttons.child(
            th::primary("Send now", None, "compose-send", t)
                .on_press(|s: &mut State| s.save_comment(true)),
        );
    }
    col()
        .key("compose-card")
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .radius(10.0)
        .fill(t.card)
        .border(1.0, t.accent)
        .child(kinds)
        .child(input)
        .child(buttons)
}

// ------------------------------------------------------------- finder

fn compose_edit(s: &mut State) -> &mut TextEdit {
    match &mut s.review.compose {
        Some(c) => &mut c.edit,
        None => &mut s.review.scratch,
    }
}

fn finder_edit(s: &mut State) -> &mut TextEdit {
    match &mut s.review.finder {
        Some(f) => &mut f.edit,
        None => &mut s.review.scratch,
    }
}

fn finder(s: &State, t: &Theme) -> El {
    let Some(f) = &s.review.finder else {
        return el();
    };
    let mut list = col().w_full().gap(1.0);
    for (i, p) in f.paths.iter().take(30).enumerate() {
        let path = p.clone();
        let in_diff = s.review.entry(p).is_some();
        list = list.child(
            row()
                .key(format!("find-{i}"))
                .w_full()
                .gap(8.0)
                .padding(6.0)
                .px(10.0)
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .role("button")
                .label(p.clone())
                .hover_fill(t.hover)
                .fill(if i == 0 { t.raised } else { Color::TRANSPARENT })
                .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                    s.finder_pick(Some(path.clone()), tx)
                })
                .child(
                    text(p.clone())
                        .font(ty::MONO)
                        .color(t.text)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .children(in_diff.then(|| text("changed").font(ty::SMALL).color(t.accent))),
        );
    }
    el().key("finder-layer")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(Color {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.35,
                })
                .on_press(|s: &mut State| s.review.finder = None),
        )
        .child(
            col()
                .key("finder")
                .absolute(0.0, 60.0)
                .w_full()
                .items_center()
                .child(
                    col()
                        .w(560.0)
                        .max_w(560.0)
                        .gap(8.0)
                        .padding(12.0)
                        .radius(12.0)
                        .fill(t.card)
                        .border(1.0, t.card_border)
                        .child(
                            text_input(&f.edit, ty::INPUT)
                                .key("review-finder")
                                .label("Open file")
                                .placeholder("Open a file of the reviewed code\u{2026}", t.text3)
                                .w_full()
                                .padding(8.0)
                                .px(10.0)
                                .radius(8.0)
                                .fill(t.raised)
                                .on_edit(finder_edit)
                                .on_submit(|s: &mut State, tx: &mut Tx| s.finder_pick(None, tx)),
                        )
                        .child(list),
                ),
        )
}

// ------------------------------------------------------------- picker

fn picker(s: &State, t: &Theme) -> El {
    let p = &s.review.picker;
    let mut c = col().w_full().max_w(760.0).gap(12.0).padding(28.0);
    c = c.child(text("Burrow Review").font(ty::TITLE).color(t.text)).child(
        text("Read a change with an agent beside you: it reads the code, you ask about lines, each question becomes a branch in the chat window. The code is never changed.")
            .font(ty::UI)
            .color(t.text_secondary)
            .wrap(),
    );

    // Existing reviews.
    match &s.review.reviews {
        None => {
            c = c.child(
                text("Loading reviews\u{2026}")
                    .font(ty::SMALL)
                    .color(t.text3),
            )
        }
        Some(list) => {
            let active: Vec<_> = list
                .iter()
                .filter(|r| r.state == ReviewState::Active)
                .collect();
            let archived: Vec<_> = list
                .iter()
                .filter(|r| r.state == ReviewState::Archived)
                .collect();
            if !active.is_empty() {
                c = c.child(text("REVIEWS").font(ty::SECTION).color(t.text_secondary));
                for r in active {
                    c = c.child(review_row(r, t));
                }
            }
            if !archived.is_empty() {
                c = c.child(
                    th::ghost(
                        &format!(
                            "{} archived review{}",
                            archived.len(),
                            if archived.len() == 1 { "" } else { "s" }
                        ),
                        None,
                        "show-archived",
                        t,
                    )
                    .on_press(|s: &mut State| {
                        s.review.picker.show_archived = !s.review.picker.show_archived
                    }),
                );
                if p.show_archived {
                    for r in archived {
                        c = c.child(review_row(r, t).opacity(0.7));
                    }
                }
            }
        }
    }

    // New review.
    c = c
        .child(el().h(6.0))
        .child(text("NEW REVIEW").font(ty::SECTION).color(t.text_secondary));
    let field = |edit: &TextEdit, key: &str, label: &str, ph: &str| {
        text_input(edit, ty::INPUT)
            .key(key.to_string())
            .label(label.to_string())
            .placeholder(ph.to_string(), t.text3)
            .w_full()
            .padding(8.0)
            .px(10.0)
            .radius(10.0)
            .fill(t.raised)
    };
    c = c.child(
        row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(
                field(&p.repo, "pick-repo", "Repository", "/path/to/repository")
                    .grow(1.0)
                    .min_w(0.0)
                    .on_edit(|s: &mut State| &mut s.review.picker.repo)
                    .on_submit(|s: &mut State, _tx: &mut Tx| s.inspect_repo()),
            )
            .child(th::secondary("Check", None, "pick-inspect", t).on_press(State::inspect_repo)),
    );
    let cands = s.repo_candidates();
    if !cands.is_empty() {
        let mut r = row().w_full().gap(4.0).wrap();
        for (i, d) in cands.into_iter().enumerate() {
            let short = d.rsplit('/').next().unwrap_or(&d).to_string();
            r = r.child(
                th::pill(&short, None, format!("cand-{i}"), t)
                    .label(d.clone())
                    .on_press(move |s: &mut State| {
                        s.review.picker.repo = TextEdit::new(&d);
                        s.inspect_repo();
                    }),
            );
        }
        c = c.child(r);
    }
    if let Some(info) = &p.info {
        let mut line = info.repo.clone();
        if !info.current_branch.is_empty() {
            line.push_str(&format!(" · on {}", info.current_branch));
        }
        if info.dirty {
            line.push_str(" · uncommitted changes");
        }
        if !info.remotes.is_empty() {
            line.push_str(&format!(" · remotes: {}", info.remotes.join(", ")));
        }
        c = c.child(text(line).font(ty::SMALL).color(t.text_secondary).wrap());
    }
    let mut kinds = row().gap(6.0).center_y();
    for (k, label, key) in [
        (SourceKind::Branches, "Branches", "branches"),
        (SourceKind::PrUrl, "Pull request URL", "pr"),
        (
            SourceKind::Uncommitted,
            "Uncommitted changes",
            "uncommitted",
        ),
    ] {
        kinds = kinds.child(
            choice(label, format!("kind-{key}"), p.kind == k, t.dark)
                .on_press(move |s: &mut State| s.review.picker.kind = k),
        );
    }
    c = c.child(kinds);
    match p.kind {
        SourceKind::Branches => {
            c = c.child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(
                        field(
                            &p.source,
                            "pick-source",
                            "Source branch",
                            "source branch (the change)",
                        )
                        .grow(1.0)
                        .min_w(0.0)
                        .on_edit(|s: &mut State| &mut s.review.picker.source),
                    )
                    .child(text("\u{2192}").font(ty::UI).color(t.text3))
                    .child(
                        field(&p.target, "pick-target", "Target branch", "target branch")
                            .grow(1.0)
                            .min_w(0.0)
                            .on_edit(|s: &mut State| &mut s.review.picker.target),
                    ),
            );
        }
        SourceKind::PrUrl => {
            c = c.child(
                field(
                    &p.pr,
                    "pick-pr",
                    "Pull request URL",
                    "https://github.com/o/r/pull/12 or a Bitbucket PR",
                )
                .on_edit(|s: &mut State| &mut s.review.picker.pr),
            );
        }
        SourceKind::Uncommitted => {
            c = c.child(
                text("The working tree's changes against HEAD, untracked files included. Reviewed in place: no worktree.")
                    .font(ty::SMALL)
                    .color(t.text_secondary)
                    .wrap(),
            );
        }
    }
    c = c.child(
        field(
            &p.context,
            "pick-context",
            "Context",
            "Context for the agent (optional): ticket, what to look for\u{2026}",
        )
        .min_h(70.0)
        .on_edit(|s: &mut State| &mut s.review.picker.context),
    );
    let backend = p
        .backend
        .clone()
        .unwrap_or_else(|| burrow_client::view::default_backend(&s.model).to_string());
    let mut go =
        row().w_full().gap(8.0).center_y().child(
            th::pill(
                burrow_protocol::backends::label(&backend),
                None,
                "pick-backend",
                t,
            )
            .on_press(|s: &mut State| {
                let cur =
                    s.review.picker.backend.clone().unwrap_or_else(|| {
                        burrow_client::view::default_backend(&s.model).to_string()
                    });
                s.review.picker.backend =
                    Some(burrow_client::view::next_backend(&s.model, &cur).to_string());
            }),
        );
    go = go.child(spacer());
    if p.creating.is_some() {
        go = go.child(
            text("Starting the review\u{2026}")
                .font(ty::UI)
                .color(t.text_secondary),
        );
    } else {
        go = go.child(
            th::primary("Start review", None, "pick-create", t).on_press(State::create_review),
        );
    }
    c = c.child(go);
    if let Some(e) = &p.error {
        c = c.child(text(e.clone()).font(ty::UI).color(t.danger).wrap());
    }
    col()
        .key("picker")
        .w_full()
        .h_full()
        .fill(t.bg)
        .scroll(ScrollSpec::default())
        .items_center()
        .child(c)
}

fn review_row(r: &burrow_protocol::review::Review, t: &Theme) -> El {
    let id = r.id.clone();
    let src = match r.source_kind {
        SourceKind::Uncommitted => "uncommitted changes".to_string(),
        _ => format!("{} \u{2192} {}", r.source_ref, r.target_ref),
    };
    let drafts = r.drafts().count();
    let asked = r.comments.iter().filter(|c| c.thread_id.is_some()).count();
    let mut meta = format!("{} · {src}", r.repo_path);
    if asked > 0 {
        meta.push_str(&format!(" · {asked} asked"));
    }
    if drafts > 0 {
        meta.push_str(&format!(
            " · {drafts} draft{}",
            if drafts == 1 { "" } else { "s" }
        ));
    }
    row()
        .key(format!("rev-{id}"))
        .w_full()
        .gap(10.0)
        .padding(10.0)
        .px(12.0)
        .radius(10.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(r.title.clone())
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open_review(&id, tx))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(r.title.clone())
                        .font(ty::UI_STRONG)
                        .color(t.text)
                        .truncate(),
                )
                .child(
                    text(meta)
                        .font(ty::SMALL)
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
}
