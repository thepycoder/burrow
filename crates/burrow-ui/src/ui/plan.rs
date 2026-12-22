//! The plan panel (SPEC §6.8d): the agent's to-do list for its current
//! work, above the composer with the background tasks. Folded, it shows
//! "Plan done/total" and the step the agent is at; unfolded, every step:
//! a check when done, a pulsing ring while it runs, an empty circle when
//! still to come. Hidden while the thread has no plan; once every step is
//! done and no turn runs, it stays folded.

use burrow_protocol::{PlanStatus, PlanStep, Thread, plan_current, plan_progress};
use rune::{Cursor, El, col, el, icon, row, text};

use super::icons;
use super::theme::{self as th, ty};
use crate::State;

/// Whether `thread`'s plan shows every step: as the user left it (folded
/// at first), but folded once it is all done and no turn runs.
pub fn is_open(s: &State, thread: &Thread) -> bool {
    let (done, total) = plan_progress(&thread.plan);
    let over = done == total && !thread.state.is_busy();
    !over && s.plan_open.get(&thread.id).copied().unwrap_or(false)
}

pub fn panel(s: &State, thread: &Thread, t: &th::Theme) -> Option<El> {
    if thread.plan.is_empty() {
        return None;
    }
    let open = is_open(s, thread);
    let (done, total) = plan_progress(&thread.plan);
    let id = thread.id.clone();
    let header = row()
        .key("plan-toggle")
        .w_full()
        .gap(6.0)
        .center_y()
        .padding(2.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .hover_fill(t.hover)
        .role("button")
        .label(if open {
            "Hide the plan's steps"
        } else {
            "Show the plan's steps"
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
        .child(text("Plan").font(ty::SMALL).color(t.text_secondary))
        .child(
            text(format!("{done}/{total}"))
                .key("plan-progress")
                .font(ty::SMALL)
                .color(t.text3),
        )
        .on_press(move |s: &mut State| {
            let open = s.model.thread(&id).is_some_and(|th| is_open(s, th));
            s.plan_open.insert(id.clone(), !open);
        });
    let mut c = col().key("plan").w_full().gap(4.0).child(header);
    if open {
        let steps = col()
            .key("plan-steps")
            .w_full()
            .gap(3.0)
            .pl(4.0)
            .max_h(220.0)
            .scroll(rune::ScrollSpec::default())
            .children(
                thread
                    .plan
                    .iter()
                    .enumerate()
                    .map(|(i, step)| step_row(step, format!("plan-step-{i}"), t)),
            );
        c = c.child(steps);
    } else if let Some(step) = plan_current(&thread.plan) {
        c = c.child(el().pl(4.0).child(step_row(step, "plan-current".into(), t)));
    }
    Some(c)
}

/// One step: its mark and its text (its running form while it runs).
fn step_row(step: &PlanStep, key: String, t: &th::Theme) -> El {
    let (mark, color) = match step.status {
        PlanStatus::Completed => (icon(&icons::CHECK, 12.0).color(t.text3), t.text3),
        PlanStatus::InProgress => (
            el().size(10.0, 10.0)
                .radius(5.0)
                .border(1.8, t.accent)
                .a11y_hidden()
                .looping(super::MARKER.spec()),
            t.text,
        ),
        PlanStatus::Pending => (
            el().size(10.0, 10.0)
                .radius(5.0)
                .border(1.2, t.text3)
                .a11y_hidden(),
            t.text_secondary,
        ),
    };
    row()
        .key(key)
        .w_full()
        .gap(8.0)
        .center_y()
        .child(el().size(12.0, 12.0).center().child(mark))
        .child(
            text(step.label().to_string())
                .font(ty::UI)
                .color(color)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
}
