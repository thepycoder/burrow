//! The overview (SPEC §6.5b): what the centre shows while no thread is open.
//! One panel per topic with its latest sessions, the panels that want the
//! user first. The left bar is the slim version of the same list.

use super::theme::{self as th, ty};
use burrow_client::view::{self, TopicGroup, TopicKind, TreeNode};
use burrow_protocol::{ThreadState, backends};
use rune::{Cursor, Cx, El, ScrollSpec, Tx, col, el, row, text};

use super::{
    MARKER, dot, header_bar, icons, left, marker, menu, menu_button, overlays, state_color,
};
use crate::{State, TopicForm};

/// The narrowest a column of panels gets before there is one less.
const PANEL_W: f32 = 360.0;
const GAP: f32 = 14.0;
const PAD: f32 = 20.0;

/// Branches listed under a session before "+3 more".
const BRANCHES: usize = 4;

pub fn page(s: &State, cx: &mut Cx<State>, c: El, dark: bool, narrow: bool) -> El {
    let t = th::theme(dark);
    let now = overlays::now_ms();
    let mut groups = view::topics(&s.model, now);
    // What waits on the user leads; the rest keep their order (recent
    // first, loose and imported sessions last).
    groups.sort_by_key(|g| (!g.any_needs_input, g.unread == 0 || !is_topic(g)));
    let (small, panels): (Vec<_>, Vec<_>) = groups
        .iter()
        .partition(|g| (g.quiet || g.kind == TopicKind::Imported) && !opened(s, g));

    let header = header_bar(dark)
        .child(menu_button(narrow, s.left_open, dark))
        .child(text("Overview").font(ty::TITLE).color(t.text))
        .child(el().grow(1.0))
        .child(
            th::secondary("New topic", Some(&icons::TOPIC), "overview-new-topic", &t)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.name_topic(TopicForm::New(None), tx)),
        )
        .child(
            th::primary("New session", Some(&icons::PLUS), "overview-new", &t)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.begin_new_session(None, tx)),
        );

    let width = cx.layout_with("center", |r| r[2]).unwrap_or(900.0) - 2.0 * PAD;
    let n = (((width + GAP) / (PANEL_W + GAP)) as usize).clamp(1, 4);
    // Each panel goes under the shortest column so far, so they read in
    // order from the top left and no column trails far below.
    let column = ((width + GAP) / n as f32 - GAP).floor();
    let mut cols: Vec<(f32, El)> = (0..n)
        .map(|_| (0.0, col().w(column).min_w(0.0).gap(GAP)))
        .collect();
    for g in panels {
        let (el, h) = panel(s, g, now, dark);
        let at = (0..n)
            .min_by(|a, b| cols[*a].0.total_cmp(&cols[*b].0))
            .unwrap_or(0);
        let (height, column) = std::mem::replace(&mut cols[at], (0.0, rune::el()));
        cols[at] = (height + h + GAP, column.child(el));
    }
    let mut body = col().w_full().gap(GAP).padding(PAD).child(
        row()
            .w_full()
            .gap(GAP)
            .children(cols.into_iter().map(|c| c.1)),
    );
    if !small.is_empty() {
        body = body
            .child(text("QUIET").font(ty::SECTION).color(t.text3).padding(4.0))
            .child(
                row()
                    .w_full()
                    .flex_wrap()
                    .gap(8.0)
                    .children(small.into_iter().map(|g| quiet_pill(g, &t))),
            );
    }
    c.child(header).child(
        col()
            .key("overview")
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .scroll(ScrollSpec::default())
            .child(body),
    )
}

fn is_topic(g: &TopicGroup) -> bool {
    matches!(g.kind, TopicKind::Topic(_))
}

/// A quiet group the user opened (as in the left bar).
fn opened(s: &State, g: &TopicGroup) -> bool {
    s.toggled_topics.contains(g.kind.key())
}

fn quiet_pill(g: &TopicGroup, t: &th::Theme) -> El {
    let key = g.kind.key().to_string();
    let label = format!("{} ({})", g.name, g.trees.len());
    let pill =
        th::secondary(&label, None, format!("quiet-{key}"), t).on_press(move |s: &mut State| {
            s.toggled_topics.insert(key.clone());
        });
    match &g.kind {
        TopicKind::Topic(id) => menu::on_topic(pill, id),
        _ => pill,
    }
}

/// A topic's panel and about how high it is.
fn panel(s: &State, g: &TopicGroup, now: i64, dark: bool) -> (El, f32) {
    let t = th::theme(dark);
    let all = s.all_topics.contains(g.kind.key());
    let mut head = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text(g.name.clone())
                .font(ty::TITLE)
                .color(if is_topic(g) {
                    t.text
                } else {
                    t.text_secondary
                })
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .child(
            text(g.trees.len().to_string())
                .font(ty::SMALL)
                .color(t.text3),
        )
        .child(el().grow(1.0));
    if g.quiet || g.kind == TopicKind::Imported {
        let key = g.kind.key().to_string();
        head = head.child(
            th::icon_button(&icons::CHEVRON_DOWN, "Fold", format!("fold-{key}"), &t).on_press(
                move |s: &mut State| {
                    s.toggled_topics.remove(&key);
                },
            ),
        );
    }
    if let TopicKind::Topic(id) = &g.kind {
        let (more, new) = (id.clone(), id.clone());
        head = head
            .child(
                th::icon_button(&icons::MORE, "Topic menu", menu::topic_button_key(id), &t)
                    .on_press(move |s: &mut State| {
                        menu::open(s, &more, (0.0, 0.0), crate::MenuKind::TopicButton)
                    }),
            )
            .child(
                th::icon_button(
                    &icons::PLUS,
                    &format!("New session in {}", g.name),
                    format!("panel-new-{id}"),
                    &t,
                )
                .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                    s.begin_new_session(Some(new.clone()), tx)
                }),
            );
    }
    if let TopicKind::Topic(id) = &g.kind {
        head = menu::on_topic(head, id);
    }
    let mut height = 64.0;
    let mut list = col().w_full().gap(2.0);
    if g.trees.is_empty() {
        height += 28.0;
        list = list.child(
            text("Nothing here yet. Start a session with +, or right-click one to move it here.")
                .font(ty::SMALL)
                .color(t.text3)
                .wrap()
                .padding(6.0),
        );
    }
    for tree in g.shown(all).take(left::ALL_TREES) {
        let (el, h) = session(tree, now, dark);
        height += h;
        list = list.child(el);
    }
    if let Some(more) = left::more_link(s, g, dark) {
        height += 28.0;
        list = list.child(more.px(8.0));
    }
    let panel = col()
        .key(format!("panel-{}", g.kind.key()))
        .w_full()
        .gap(6.0)
        .padding(12.0)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(head)
        .child(list);
    (panel, height)
}

/// One session: its title, agent and age, where it got to, its branches.
fn session(tree: &TreeNode, now: i64, dark: bool) -> (El, f32) {
    let t = th::theme(dark);
    let th = tree.thread;
    let mut height = 34.0;
    let mut top = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(mark(th, dark))
        .child(
            text(view::label(th, 12))
                .font(if th.is_done_unread() {
                    ty::UI_STRONG
                } else {
                    ty::UI
                })
                .color(t.text)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if th.todo {
        top = top.child(left::todo_badge(true, &t));
    }
    if !view::is_claude(&th.backend) {
        top = top.child(
            text(backends::short_label(&th.backend))
                .font(ty::SMALL)
                .color(t.text3),
        );
    }
    top = top.child(text(age(now - tree.latest)).font(ty::SMALL).color(t.text3));
    let mut body = col().w_full().gap(2.0).child(top);
    if let Some(line) = status_line(th) {
        height += 18.0;
        body = body.child(
            text(line)
                .font(ty::SMALL)
                .color(t.text_secondary)
                .truncate()
                .px(16.0),
        );
    }
    let mut list = col().w_full().child(press_row(
        body.key(format!("session-{}", th.id)),
        &th.id,
        &t,
    ));
    let mut branches = Vec::new();
    flatten(tree, &mut branches);
    // Those that want the user first, then the latest.
    branches.sort_by_key(|n| {
        let b = n.thread;
        let own = b.state.is_busy() || b.is_done_unread() || b.todo;
        let waits = b.state == ThreadState::NeedsInput;
        (!waits, !own, std::cmp::Reverse(b.updated_at))
    });
    let more = branches.len().saturating_sub(BRANCHES);
    for b in branches.into_iter().take(BRANCHES) {
        height += 26.0;
        let line = row()
            .key(format!("branch-{}", b.thread.id))
            .w_full()
            .gap(8.0)
            .center_y()
            .child(el().w(10.0))
            .child(mark(b.thread, dark))
            .child(
                text(view::label(b.thread, 10))
                    .font(ty::SMALL)
                    .color(t.text_secondary)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(
                text(age(now - b.thread.updated_at))
                    .font(ty::SMALL)
                    .color(t.text3),
            );
        list = list.child(press_row(line, &b.thread.id, &t));
    }
    if more > 0 {
        height += 20.0;
        list = list.child(
            text(format!("+{more} more"))
                .font(ty::SMALL)
                .color(t.text3)
                .px(42.0),
        );
    }
    (list, height)
}

/// Opens `thread` on a press, its menu on a right-click.
fn press_row(e: El, thread: &str, t: &th::Theme) -> El {
    let id = thread.to_string();
    let e = e
        .padding(5.0)
        .px(8.0)
        .radius(8.0)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx));
    menu::on_thread(e, thread)
}

fn flatten<'a, 'b>(n: &'b TreeNode<'a>, out: &mut Vec<&'b TreeNode<'a>>) {
    for c in &n.children {
        out.push(c);
        flatten(c, out);
    }
}

fn mark(th: &burrow_protocol::Thread, dark: bool) -> El {
    let t = th::theme(dark);
    match th.state {
        ThreadState::Running => {
            dot(state_color(ThreadState::Running, dark), 8.0).looping(MARKER.spec())
        }
        ThreadState::Idle if th.color.is_none() => dot(t.separator, 8.0),
        _ => marker(th, dark, 8.0),
    }
}

/// Where a session got to: what it waits for, or its last answer's start.
fn status_line(th: &burrow_protocol::Thread) -> Option<String> {
    if let Some(p) = &th.pending {
        return Some(format!("Waits for you: {}", p.summary));
    }
    th.error
        .clone()
        .or_else(|| th.last_answer_line.clone())
        .map(|l| plain(&l))
        .filter(|l| !l.is_empty())
}

/// A line of Markdown without its marks: links as their text, no bold,
/// code or heading signs.
fn plain(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find('[') {
        let link = rest[i..].find("](").and_then(|m| {
            let end = rest[i + m..].find(')')?;
            Some((&rest[i + 1..i + m], i + m + end + 1))
        });
        let Some((label, end)) = link else { break };
        out.push_str(&rest[..i]);
        out.push_str(label);
        rest = &rest[end..];
    }
    out.push_str(rest);
    let out = out.replace("**", "").replace('`', "");
    out.trim_start_matches(['#', '>', ' ']).trim().to_string()
}

/// "now", "12m", "5h", "3d".
fn age(ms: i64) -> String {
    match ms.max(0) / 60_000 {
        0 => "now".into(),
        m if m < 60 => format!("{m}m"),
        m if m < 48 * 60 => format!("{}h", m / 60),
        m => format!("{}d", m / (24 * 60)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_lines_lose_their_markdown() {
        for (md, want) in [
            ("**Next:** print `body.stl`", "Next: print body.stl"),
            ("## See [the sheet](https://x.y/z) now", "See the sheet now"),
            ("array[0] and [half", "array[0] and [half"),
        ] {
            assert_eq!(super::plain(md), want);
        }
    }

    #[test]
    fn ages_are_short() {
        let min = 60_000;
        for (ms, want) in [
            (-5, "now"),
            (59 * min, "59m"),
            (47 * 60 * min, "47h"),
            (49 * 60 * min, "2d"),
        ] {
            assert_eq!(super::age(ms), want);
        }
    }
}
