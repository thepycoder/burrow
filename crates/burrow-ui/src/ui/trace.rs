//! A subagent's trace, opened from the background tasks panel: what it
//! was asked, its thinking, tool calls and reply, in place of the focused
//! thread's conversation. A strip above it names the subagent and leads
//! back; the panel stays below, to go from one subagent to the next.

use burrow_client::trace_key;
use burrow_protocol::{TaskStatus, tasks::format_elapsed};
use rune::{Cursor, Cx, El, col, icon, row, text};

use super::conv::{self, PaneRole};
use super::icons;
use super::theme::{self as th, ty};
use crate::State;

pub fn pane(s: &State, cx: &mut Cx<State>, thread: &str, task: &str, dark: bool) -> El {
    let t = th::theme(dark);
    let found = s
        .model
        .thread(thread)
        .and_then(|th| th.tasks.iter().find(|x| x.id == task));
    let name = found.map_or_else(|| "Subagent".to_string(), |x| x.name.clone());
    let mut about: Vec<String> = Vec::new();
    if let Some(a) = found.and_then(|x| x.agent_type.clone()) {
        about.push(a);
    }
    if let Some(x) = found {
        let elapsed = format_elapsed(x.elapsed_ms(now_ms()));
        about.push(match x.status {
            TaskStatus::Running => format!("running \u{b7} {elapsed}"),
            TaskStatus::Completed => format!("done \u{b7} {elapsed}"),
            TaskStatus::Failed => format!("failed \u{b7} {elapsed}"),
            TaskStatus::Stopped => format!("stopped \u{b7} {elapsed}"),
        });
    }
    let running = found.is_some_and(|x| x.is_running());
    let back = row()
        .key("trace-back")
        .gap(6.0)
        .padding(5.0)
        .px(8.0)
        .radius(8.0)
        .center_y()
        .cursor(Cursor::Pointer)
        .hover_fill(t.hover)
        .role("button")
        .label("Back to the conversation")
        .on_press(State::close_trace)
        .child(icon(&icons::ARROW_LEFT, 15.0).color(t.text_secondary))
        .child(text("Conversation").font(ty::UI).color(t.text_secondary));
    let strip = row()
        .key("trace-strip")
        .w_full()
        .gap(10.0)
        .padding(8.0)
        .px(12.0)
        .center_y()
        .fill(t.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator)
        .child(back)
        .child(icon(&icons::SPARK, 15.0).color(if running { t.accent } else { t.text3 }))
        .child(
            text(name)
                .font(ty::UI)
                .color(t.text)
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .child(
            text(about.join(" \u{b7} "))
                .key("trace-status")
                .font(ty::SMALL)
                .color(t.text3)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    col()
        .key("trace")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .child(strip)
        .child(conv::pane(
            s,
            cx,
            &trace_key(thread, task),
            PaneRole::Trace,
            dark,
        ))
}

fn now_ms() -> i64 {
    rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
