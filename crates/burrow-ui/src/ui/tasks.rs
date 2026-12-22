//! The background tasks panel (SPEC §6.8b): a thread's subagents,
//! background commands and workflow runs, above the composer. A header
//! counts them and folds the list; it is open while something runs, unless
//! folded. Each task: its kind, name and elapsed time (or how it ended),
//! what it does now; a workflow adds its phases with done/total, its
//! running agents and what is up next. A subagent opens its trace in
//! place of the conversation (see `trace::pane`).

use burrow_client::view;
use burrow_protocol::{
    AgentState, BackgroundTask, ClientMsg, TaskKind, TaskStatus, Thread, backends, features,
    tasks::{format_elapsed, workflow_agent_id},
};
use rune::{Cursor, El, col, el, icon, row, text};

use super::icons;
use super::theme::{self as th, ty};
use crate::State;

/// Running agents listed under a workflow, at most.
const AGENTS_SHOWN: usize = 4;

fn now_ms() -> i64 {
    rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// "2 running · 3 done · 1 failed".
fn counts(tasks: &[BackgroundTask]) -> String {
    let n = |s: TaskStatus| tasks.iter().filter(|t| t.status == s).count();
    [
        (n(TaskStatus::Running), "running"),
        (n(TaskStatus::Completed), "done"),
        (n(TaskStatus::Failed), "failed"),
        (n(TaskStatus::Stopped), "stopped"),
    ]
    .into_iter()
    .filter(|(k, _)| *k > 0)
    .map(|(k, w)| format!("{k} {w}"))
    .collect::<Vec<_>>()
    .join(" \u{b7} ")
}

/// Whether the panel of `thread` is open: as the user left it, else while
/// a task runs.
pub fn is_open(s: &State, thread: &Thread) -> bool {
    s.tasks_open
        .get(&thread.id)
        .copied()
        .unwrap_or_else(|| thread.tasks.iter().any(BackgroundTask::is_running))
}

pub fn panel(s: &State, thread: &Thread, t: &th::Theme) -> Option<El> {
    if thread.tasks.is_empty() {
        return None;
    }
    let open = is_open(s, thread);
    let id = thread.id.clone();
    let header = row()
        .key("tasks-toggle")
        .w_full()
        .gap(6.0)
        .center_y()
        .padding(2.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .hover_fill(t.hover)
        .role("button")
        .label(if open {
            "Hide background tasks"
        } else {
            "Show background tasks"
        })
        .child(
            icon(
                if open {
                    &icons::CHEVRON_DOWN
                } else {
                    &icons::CHEVRON_RIGHT
                },
                13.0,
            )
            .color(t.text3),
        )
        .child(
            text("Background tasks")
                .font(ty::SMALL)
                .color(t.text_secondary),
        )
        .child(
            text(counts(&thread.tasks))
                .font(ty::SMALL)
                .color(t.text3)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .on_press(move |s: &mut State| {
            let open = s.model.thread(&id).is_some_and(|th| is_open(s, th));
            s.tasks_open.insert(id.clone(), !open);
        });
    let mut c = col().key("tasks").w_full().gap(6.0).child(header);
    if open {
        let now = now_ms();
        let traces = s.model.has_feature(features::TASK_TRACE);
        let opts = CardOpts {
            thread: &thread.id,
            traces,
            stop: s.model.has_feature(features::STOP_TASK)
                && backends::can_stop_task(&thread.backend),
            shown: s
                .trace
                .as_ref()
                .filter(|(th, _)| *th == thread.id)
                .map(|(_, id)| id.as_str()),
        };
        // Running first (newest first), then the finished (newest first).
        let mut list: Vec<&BackgroundTask> = thread.tasks.iter().collect();
        list.reverse();
        list.sort_by_key(|t| !t.is_running());
        let rows = col()
            .key("tasks-list")
            .w_full()
            .gap(6.0)
            .max_h(260.0)
            .scroll(rune::ScrollSpec::default())
            .children(list.into_iter().map(|task| {
                let card = task_card(task, now, &opts, t);
                if task.kind != TaskKind::Agent || !traces {
                    return card;
                }
                // A subagent: its trace opens in place of the conversation.
                let shown = s
                    .trace
                    .as_ref()
                    .is_some_and(|(th, id)| *th == thread.id && *id == task.id);
                let (th, id) = (thread.id.clone(), task.id.clone());
                let card = card
                    .cursor(Cursor::Pointer)
                    .hover_fill(t.hover)
                    .role("button")
                    .label(if shown {
                        "Back to the conversation"
                    } else {
                        "Show this subagent's trace"
                    })
                    .on_press(move |s: &mut State| s.toggle_trace(&th, &id));
                if shown {
                    card.border(1.0, t.accent)
                } else {
                    card
                }
            }));
        c = c.child(rows);
    }
    Some(c)
}

/// What a task card may offer besides showing the task.
struct CardOpts<'a> {
    thread: &'a str,
    /// Subagent traces can be read (a workflow's running agents open theirs).
    traces: bool,
    /// A running task can be stopped alone.
    stop: bool,
    /// The task (or workflow agent) whose trace is shown.
    shown: Option<&'a str>,
}

/// A small stop button for a running task.
fn stop_button(thread: &str, task: &str, t: &th::Theme) -> El {
    let (thread, id) = (thread.to_string(), task.to_string());
    row()
        .key(format!("task-stop-{task}"))
        .padding(3.0)
        .radius(6.0)
        .center_y()
        .cursor(Cursor::Pointer)
        .hover_fill(t.hover)
        .role("button")
        .label("Stop this task")
        .on_press(move |s: &mut State| {
            s.send(ClientMsg::StopTask {
                thread: thread.clone(),
                task: id.clone(),
            });
        })
        .child(icon(&icons::STOP, 12.0).color(t.text3))
}

fn task_card(task: &BackgroundTask, now: i64, o: &CardOpts, t: &th::Theme) -> El {
    let glyph = match task.kind {
        TaskKind::Bash => &icons::TERMINAL,
        TaskKind::Workflow => &icons::AGENTS,
        TaskKind::Agent => &icons::SPARK,
        TaskKind::Other => &icons::TOOL,
    };
    let elapsed = format_elapsed(task.elapsed_ms(now));
    let (status, status_color) = match task.status {
        TaskStatus::Running => (elapsed, t.accent),
        TaskStatus::Completed => (format!("Done \u{b7} {elapsed}"), t.text3),
        TaskStatus::Failed => (format!("Failed \u{b7} {elapsed}"), t.danger),
        TaskStatus::Stopped => (format!("Stopped \u{b7} {elapsed}"), t.text3),
    };
    let running = task.is_running();
    let name_color = if running { t.text } else { t.text_secondary };
    let mut card = col()
        .key(format!("task-{}", task.id))
        .w_full()
        .gap(4.0)
        .padding(7.0)
        .px(10.0)
        .radius(10.0)
        .fill(t.raised)
        .child(
            row()
                .w_full()
                .gap(7.0)
                .center_y()
                .child(icon(glyph, 14.0).color(if running { t.accent } else { t.text3 }))
                .child(
                    text(task.name.clone())
                        .font(ty::UI)
                        .color(name_color)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    text(status)
                        .key(format!("task-status-{}", task.id))
                        .font(ty::SMALL)
                        .color(status_color),
                )
                .children((running && o.stop).then(|| stop_button(o.thread, &task.id, t))),
        );
    // What it is and what it does now (or how it ended).
    let mut about: Vec<String> = Vec::new();
    if let Some(a) = task.workflow.as_ref().or(task.agent_type.as_ref()) {
        about.push(a.clone());
    }
    match (&task.summary, &task.last_tool) {
        (Some(s), _) => about.push(view::words(s, 30)),
        (None, Some(tool)) if running => about.push(format!("using {tool}")),
        _ => {}
    }
    if task.tool_uses > 0 {
        about.push(format!(
            "{} tool {}",
            task.tool_uses,
            if task.tool_uses == 1 { "use" } else { "uses" }
        ));
    }
    if !about.is_empty() {
        card = card.child(
            text(about.join(" \u{b7} "))
                .font(ty::SMALL)
                .color(t.text3)
                .wrap(),
        );
    }
    if !task.phases.is_empty() {
        card = card.child(phases(task, t));
    }
    let agents: Vec<_> = task
        .agents
        .iter()
        .filter(|a| a.state == AgentState::Running)
        .take(AGENTS_SHOWN)
        .collect();
    for a in agents {
        let line = match &a.activity {
            Some(act) => format!("{} \u{2014} {act}", a.label),
            None => a.label.clone(),
        };
        let mut agent = row()
            .gap(6.0)
            .center_y()
            .pl(4.0)
            .child(el().size(5.0, 5.0).radius(3.0).fill(t.accent))
            .child(
                text(line)
                    .font(ty::SMALL)
                    .color(t.text_secondary)
                    .truncate()
                    .min_w(0.0),
            );
        if o.traces {
            // A workflow agent opens its own trace.
            let id = workflow_agent_id(&task.id, &a.label);
            let shown = o.shown == Some(id.as_str());
            let thread = o.thread.to_string();
            agent = agent
                .key(format!("task-agent-{id}"))
                .radius(6.0)
                .pr(4.0)
                .cursor(Cursor::Pointer)
                .hover_fill(t.hover)
                .role("button")
                .label(if shown {
                    "Back to the conversation"
                } else {
                    "Show this agent's trace"
                })
                .on_press(move |s: &mut State| s.toggle_trace(&thread, &id));
            if shown {
                agent = agent.border(1.0, t.accent);
            }
        }
        card = card.child(agent);
    }
    if let Some(next) = task.up_next() {
        card = card.child(
            text(format!("Up next: {next}"))
                .font(ty::SMALL)
                .color(t.text3)
                .truncate(),
        );
    }
    card
}

/// A workflow's phases, each with its agents done of all, and how many
/// run or failed.
fn phases(task: &BackgroundTask, t: &th::Theme) -> El {
    row()
        .gap(6.0)
        .flex_wrap()
        .children(task.phases.iter().enumerate().map(|(i, p)| {
            let mut label = format!("{} {}/{}", p.title, p.done, p.total);
            if p.running > 0 {
                label.push_str(&format!(" \u{b7} {} running", p.running));
            }
            if p.failed > 0 {
                label.push_str(&format!(" \u{b7} {} failed", p.failed));
            }
            let color = if p.failed > 0 {
                t.danger
            } else if p.running > 0 {
                t.accent
            } else if p.is_finished() {
                t.text_secondary
            } else {
                t.text3
            };
            row()
                .key(format!("phase-{}-{i}", task.id))
                .gap(4.0)
                .padding(2.0)
                .px(7.0)
                .radius(7.0)
                .border(1.0, t.card_border)
                .center_y()
                .children(
                    p.is_finished()
                        .then(|| icon(&icons::CHECK, 11.0).color(t.text3)),
                )
                .child(text(label).font(ty::SMALL).color(color))
        }))
}
