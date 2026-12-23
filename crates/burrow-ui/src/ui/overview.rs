//! The overview (SPEC §6.5b): what the centre shows while no thread is open.
//! The topics by recency: a panel with the latest sessions for those the
//! user is in these days, a line for the others. The left bar is the slim
//! version of the same list.

use super::theme::{self as th, ty};
use burrow_client::view::{self, TopicGroup, TopicKind, TreeNode};
use burrow_protocol::{ThreadState, backends};
use rune::{Cursor, Cx, El, ScrollSpec, Tx, col, el, icon, row, text, text_input};

use super::{
    MARKER, dot, header_bar, icons, left, marker, menu, menu_button, overlays, state_color,
};
use crate::{State, TopicForm};

/// The narrowest a column of panels gets before there is one less.
const PANEL_W: f32 = 360.0;
const GAP: f32 = 14.0;
const PAD: f32 = 20.0;
const PANEL_PAD: f32 = 12.0;

/// Branches listed under a session before "+3 more".
const BRANCHES: usize = 4;

pub fn page(s: &State, cx: &mut Cx<State>, c: El, dark: bool, narrow: bool) -> El {
    let t = th::theme(dark);
    let now = overlays::now_ms();
    let query = s.overview_filter.text.trim().to_string();
    let searching = !query.is_empty();
    // The most recently active first, whatever else goes on in them.
    let mut groups = view::search_topics(view::topics(&s.model, now), &query);
    // Sessions without a topic go under the panels, across the page.
    let loose = groups.iter().position(|g| g.kind == TopicKind::Loose);
    let loose = loose.map(|i| groups.remove(i));
    // A panel for the topics the user is in (and for every match); a line
    // for the others, a pill for those long quiet.
    let (panels, others): (Vec<_>, Vec<_>) = groups.iter().partition(|g| searching || g.hot);
    let (quiet, earlier): (Vec<_>, Vec<_>) = others
        .into_iter()
        .partition(|g| (g.quiet || g.kind == TopicKind::Imported) && !opened(s, g));
    // Enter opens what's listed first.
    let first = panels
        .iter()
        .copied()
        .chain(loose.as_ref())
        .find_map(|g| g.trees.first())
        .map(|n| n.thread.id.clone());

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
    let search = row()
        .w_full()
        .gap(10.0)
        .padding(10.0)
        .px(14.0)
        .radius(12.0)
        .center_y()
        .fill(t.raised)
        .child(icon(&icons::SEARCH, 18.0).color(t.text3))
        .child(
            text_input(&s.overview_filter, ty::INPUT)
                .key(SEARCH)
                .label("Search topics and sessions")
                .placeholder("Search topics and sessions", t.text3)
                .grow(1.0)
                .min_w(0.0)
                .on_edit(|s: &mut State| &mut s.overview_filter)
                .on_escape(|s: &mut State, _tx: &mut Tx| s.overview_filter.clear())
                .on_submit(move |s: &mut State, tx: &mut Tx| {
                    if let Some(id) = &first {
                        s.open(id, tx);
                    }
                }),
        );

    let width = cx.layout_with("center", |r| r[2]).unwrap_or(900.0) - 2.0 * PAD;
    let n = columns(width);
    // Across, then down: they read in order from the top left.
    let column_w = column_width(width, n);
    let mut cols: Vec<El> = (0..n)
        .map(|_| col().w(column_w).min_w(0.0).gap(GAP))
        .collect();
    for (i, g) in panels.iter().enumerate() {
        let at = &mut cols[i % n];
        let column = std::mem::replace(at, rune::el());
        *at = column.child(panel(s, g, now, searching, (1, column_w), dark));
    }
    let heading = |label: &str| {
        text(label.to_string())
            .font(ty::SECTION)
            .color(t.text3)
            .padding(4.0)
    };
    let mut body = col().w_full().gap(GAP).padding(PAD);
    if !panels.is_empty() {
        if !searching {
            body = body.child(heading("HOT TOPICS"));
        }
        body = body.child(row().w_full().gap(GAP).children(cols));
    }
    if let Some(g) = &loose {
        // Its sessions in as many columns as the panels above.
        body = body.child(panel(s, g, now, searching, (n, width), dark));
    }
    let waits = view::waiting(&s.model);
    if !searching && !waits.is_empty() {
        body = body.child(heading("WAITING ON YOU")).child(
            col()
                .key("waiting")
                .w_full()
                .gap(2.0)
                .padding(6.0)
                .radius(14.0)
                .fill(t.card)
                .border(1.0, t.card_border)
                .children(waits.into_iter().map(|th| waiting_row(s, th, now, dark))),
        );
    }
    if !earlier.is_empty() {
        body = body
            .child(heading("EARLIER"))
            .child(col().w_full().gap(2.0).children(earlier.iter().map(|g| {
                if opened(s, g) {
                    panel(s, g, now, false, (n, width), dark)
                } else {
                    earlier_row(s, g, now, dark)
                }
            })));
    }
    if searching && panels.is_empty() && loose.is_none() {
        body = body.child(
            text("No topic or session matches.")
                .font(ty::UI)
                .color(t.text_secondary)
                .padding(4.0),
        );
    }
    if !quiet.is_empty() {
        body = body.child(heading("QUIET")).child(
            row()
                .w_full()
                .flex_wrap()
                .gap(8.0)
                .children(quiet.into_iter().map(|g| quiet_pill(g, &t))),
        );
    }
    c.child(header)
        .child(col().w_full().padding(PAD).pb(0.0).child(search))
        .child(
            col()
                .key("overview")
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .scroll(ScrollSpec::default())
                .child(body),
        )
}

/// The overview's search field.
pub const SEARCH: &str = "overview-search";

/// Columns of panels in `width`.
fn columns(width: f32) -> usize {
    (((width + GAP) / (PANEL_W + GAP)) as usize).clamp(1, 4)
}

fn column_width(width: f32, n: usize) -> f32 {
    ((width + GAP) / n as f32 - GAP).floor()
}

/// A topic's status: a brief of a sentence or a few, each opening the
/// session it is about.
fn status(s: &State, id: &str, dark: bool) -> Option<El> {
    let t = th::theme(dark);
    let st = s.model.status(id).filter(|st| !st.lines.is_empty())?;
    let mut list = col().key(format!("status-{id}")).w_full();
    for (i, line) in st.lines.iter().enumerate() {
        let body = row().key(format!("status-{id}-{i}")).w_full().child(
            text(line.text.clone())
                .font(ty::SMALL)
                .color(t.text)
                .wrap()
                .max_lines(3)
                .grow(1.0)
                .w(0.0)
                .min_w(0.0),
        );
        list = list.child(press_row(body, &line.thread, &t));
    }
    if st.left_out > 0 {
        let n = st.left_out;
        let s = if n == 1 { "" } else { "s" };
        list = list.child(
            text(format!("Without {n} Copilot or Codex session{s}"))
                .font(ty::SMALL)
                .color(t.text3)
                .px(8.0),
        );
    }
    Some(list)
}

fn is_topic(g: &TopicGroup) -> bool {
    matches!(g.kind, TopicKind::Topic(_))
}

/// A group that starts folded and the user opened (as in the left bar).
fn opened(s: &State, g: &TopicGroup) -> bool {
    s.topic_folds.get(g.kind.key()) == Some(&true)
}

/// A topic the user isn't in these days, on one line: where it stands and
/// when it was last active. A press opens its panel in place.
fn earlier_row(s: &State, g: &TopicGroup, now: i64, dark: bool) -> El {
    let t = th::theme(dark);
    let key = g.kind.key().to_string();
    let mut line = row()
        .key(format!("earlier-{key}"))
        .w_full()
        .gap(10.0)
        .padding(7.0)
        .px(12.0)
        .radius(8.0)
        .center_y()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .child(icon(&icons::CHEVRON_RIGHT, 13.0).color(t.text3))
        .child(
            text(g.name.clone())
                .font(ty::UI_STRONG)
                .color(t.text)
                .truncate()
                .w(180.0),
        );
    let stands = match &g.kind {
        TopicKind::Topic(id) => s.model.status(id),
        _ => None,
    };
    // The brief's first sentence says the most.
    let stands = stands.and_then(|st| st.lines.first());
    line = line.child(
        text(stands.map(|l| l.text.clone()).unwrap_or_default())
            .font(ty::SMALL)
            .color(t.text_secondary)
            .truncate()
            .grow(1.0)
            .w(0.0)
            .min_w(0.0),
    );
    if g.any_needs_input {
        line = line.child(el().size(8.0, 8.0).radius(4.0).border(1.5, t.text));
    } else if g.any_running {
        line = line.child(dot(state_color(ThreadState::Running, dark), 8.0).looping(MARKER.spec()));
    }
    if g.todo > 0 {
        line = line.child(left::pin_badge(true, &t));
    }
    if g.unread > 0 {
        line = line.child(left::unread_badge(g.unread, &t));
    }
    line = line.child(text(age(now - g.latest)).font(ty::SMALL).color(t.text3));
    if let TopicKind::Topic(id) = &g.kind {
        line = menu::on_topic(line, id);
    }
    line.on_press(move |s: &mut State| {
        s.topic_folds.insert(key.clone(), true);
    })
}

/// A thread that waits on the user: what for, where it sits, and Done for
/// when it doesn't (the verdict is a small model's guess).
fn waiting_row(s: &State, th: &burrow_protocol::Thread, now: i64, dark: bool) -> El {
    let t = th::theme(dark);
    let what = match &th.pending {
        Some(p) => format!("Waits for you: {}", p.summary),
        None if th.state == ThreadState::NeedsInput => "Waits for your answer".into(),
        None => th.waiting.clone().unwrap_or_default(),
    };
    let what = what.chars().next().map_or(what.clone(), |c| {
        c.to_uppercase().chain(what.chars().skip(1)).collect()
    });
    let top = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(mark(th, dark))
        .child(
            text(view::label(th, 12))
                .font(ty::UI_STRONG)
                .color(t.text)
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .child(
            text(view::place(&s.model, th))
                .font(ty::SMALL)
                .color(t.text3)
                .truncate()
                .grow(1.0)
                .w(0.0)
                .min_w(0.0),
        )
        .child(text(age(now - th.updated_at)).font(ty::SMALL).color(t.text3));
    let body = col()
        .key(format!("waiting-{}", th.id))
        .w_full()
        .gap(2.0)
        .child(top)
        .child(
            text(what)
                .font(ty::SMALL)
                .color(t.text_secondary)
                .truncate()
                .px(16.0),
        );
    let mut line = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(press_row(body, &th.id, &t).grow(1.0).w(0.0).min_w(0.0));
    // A prompt that is open really waits; only a guess can be waved off.
    if th.state != ThreadState::NeedsInput {
        let id = th.id.clone();
        line = line.child(
            th::secondary("Done", Some(&icons::CHECK), format!("waiting-done-{id}"), &t)
                .help("It doesn't need me: take it off this list")
                .on_press(move |s: &mut State| s.dismiss_waiting(&id)),
        );
    }
    line
}

fn quiet_pill(g: &TopicGroup, t: &th::Theme) -> El {
    let key = g.kind.key().to_string();
    let label = format!("{} ({})", g.name, g.trees.len());
    let pill =
        th::secondary(&label, None, format!("quiet-{key}"), t).on_press(move |s: &mut State| {
            s.topic_folds.insert(key.clone(), true);
        });
    match &g.kind {
        TopicKind::Topic(id) => menu::on_topic(pill, id),
        _ => pill,
    }
}

/// A topic's panel, its sessions in `n` columns across the panel's `width`.
fn panel(
    s: &State,
    g: &TopicGroup,
    now: i64,
    searching: bool,
    (n, width): (usize, f32),
    dark: bool,
) -> El {
    let t = th::theme(dark);
    // A search lists every match.
    let all = searching || s.all_topics.contains(g.kind.key());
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
    if let TopicKind::Topic(id) = &g.kind
        && s.model.status_writing.contains(id)
    {
        head = head.child(text("updating…").font(ty::SMALL).color(t.text3));
    }
    if !searching && !g.hot && g.kind != TopicKind::Loose {
        let key = g.kind.key().to_string();
        head = head.child(
            th::icon_button(&icons::CHEVRON_DOWN, "Fold", format!("fold-{key}"), &t).on_press(
                move |s: &mut State| {
                    s.topic_folds.remove(&key);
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
    let mut list = col().w_full().gap(2.0);
    if let TopicKind::Topic(id) = &g.kind
        && !searching
        && let Some(lines) = status(s, id, dark)
    {
        list = list
            .child(lines.pb(4.0))
            .child(el().w_full().h(1.0).fill(t.card_border))
            .child(el().h(4.0));
    }
    if g.trees.is_empty() {
        list = list.child(
            text("Nothing here yet. Start a session with +, or right-click one to move it here.")
                .font(ty::SMALL)
                .color(t.text3)
                .wrap()
                .padding(6.0),
        );
    }
    // Down each column, then the next: the latest are all in the leftmost.
    let mut cols: Vec<El> = (0..n)
        .map(|_| {
            let c = col().min_w(0.0).gap(2.0);
            if n == 1 {
                c.w_full()
            } else {
                c.w(column_width(width - 2.0 * PANEL_PAD, n))
            }
        })
        .collect();
    let first = view::TOPIC_TREES * n;
    let shown: Vec<_> = g.shown_first(all, first).take(left::ALL_TREES).collect();
    for (i, tree) in shown.iter().enumerate() {
        let at = &mut cols[i * n / shown.len()];
        let column = std::mem::replace(at, rune::el());
        *at = column.child(session(tree, now, dark));
    }
    list = list.child(row().w_full().gap(GAP).children(cols));
    if let Some(more) = left::more_link(s, g, first, dark).filter(|_| !searching) {
        list = list.child(more.px(8.0));
    }
    col()
        .key(format!("panel-{}", g.kind.key()))
        .w_full()
        .gap(6.0)
        .padding(PANEL_PAD)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(head)
        .child(list)
}

/// One session: its title, agent and age, where it got to, its branches.
fn session(tree: &TreeNode, now: i64, dark: bool) -> El {
    let t = th::theme(dark);
    let th = tree.thread;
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
        top = top.child(left::pin_badge(true, &t));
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
        list = list.child(
            text(format!("+{more} more"))
                .font(ty::SMALL)
                .color(t.text3)
                .px(42.0),
        );
    }
    list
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
pub(super) fn age(ms: i64) -> String {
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
