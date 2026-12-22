//! A subagent's trace, opened from the background tasks panel: what it
//! was asked, its thinking, tool calls and reply, in place of the focused
//! thread's conversation. A strip above it names the subagent and leads
//! back; the panel stays below, to go from one subagent to the next.

use burrow_client::trace_key;
use burrow_protocol::{
    AgentState, TaskStatus,
    tasks::{format_elapsed, split_workflow_agent_id},
};
use rune::{Cursor, Cx, El, col, icon, row, text};

use super::conv::{self, PaneRole};
use super::icons;
use super::theme::{self as th, ty};
use crate::State;

pub fn pane(s: &State, cx: &mut Cx<State>, thread: &str, task: &str, dark: bool) -> El {
    let t = th::theme(dark);
    let tasks = s.model.thread(thread).map(|th| th.tasks.as_slice());
    let tasks = tasks.unwrap_or_default();
    let found = tasks.iter().find(|x| x.id == task);
    let mut name = found.map_or_else(|| "Subagent".to_string(), |x| x.name.clone());
    let mut about: Vec<String> = Vec::new();
    if let Some(a) = found.and_then(|x| x.agent_type.clone()) {
        about.push(a);
    }
    let mut agent_running = false;
    // A workflow's agent: named by its label, its workflow said beside.
    if found.is_none()
        && let Some((workflow, label)) = split_workflow_agent_id(task)
        && let Some(w) = tasks.iter().find(|x| x.id == workflow)
    {
        name = label.to_string();
        about.push(w.workflow.clone().unwrap_or_else(|| w.name.clone()));
        let running = w
            .agents
            .iter()
            .any(|a| a.label == label && a.state == AgentState::Running);
        about.push(if running { "running" } else { "finished" }.to_string());
        agent_running = running;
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
    let running = agent_running || found.is_some_and(|x| x.is_running());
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
