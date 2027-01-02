//! Navigation rules (SPEC §6.2, §6.5, §6.7, §6.10), as pure functions.
//!
//! The UI keeps a [`Nav`] and asks it where things go; it returns a
//! [`Target`]: which thread to show, what to scroll to, what to flash, and
//! which requests to send (OpenThread / MarkRead).

use burrow_protocol::{ClientMsg, ThreadId};

use crate::Model;

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    /// Thread to show in the main (focused) pane.
    pub focus: ThreadId,
    /// Split layout: the parent shown to the left of `focus`.
    pub split_parent: Option<ThreadId>,
    /// Scroll the focused conversation to this child's highlight and flash it.
    pub scroll_to_highlight: Option<ThreadId>,
    /// Put the cursor in the composer (a fresh branch).
    pub focus_composer: bool,
    /// Requests to send on arrival.
    pub requests: Vec<ClientMsg>,
}

impl Target {
    fn show(model: &Model, focus: &str) -> Self {
        let mut requests = vec![ClientMsg::OpenThread {
            thread: focus.to_string(),
        }];
        if model.thread(focus).is_some_and(|t| t.unread) {
            requests.push(ClientMsg::MarkRead {
                thread: focus.to_string(),
            });
        }
        Target {
            focus: focus.to_string(),
            split_parent: None,
            scroll_to_highlight: None,
            focus_composer: false,
            requests,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Nav {
    pub focus: Option<ThreadId>,
}

impl Nav {
    fn go(&mut self, t: Target) -> Target {
        self.focus = Some(t.focus.clone());
        t
    }

    /// Open a thread directly (tree entry, breadcrumb crumb): its main line
    /// (SPEC §6.2d), which is itself unless a branch of it was made main.
    pub fn open(&mut self, model: &Model, thread: &str) -> Target {
        self.open_exact(model, &crate::view::main_line(model, thread))
    }

    /// Open the thread itself, not its main line: a main branch's chip of
    /// the original line.
    pub fn open_exact(&mut self, model: &Model, thread: &str) -> Target {
        self.go(Target::show(model, thread))
    }

    /// Click on a highlight or its right-bar card: open the child (split with
    /// its parent on desktop if the setting says so), or its main line.
    pub fn open_child(&mut self, model: &Model, child: &str, desktop: bool) -> Target {
        let child = &crate::view::main_line(model, child);
        let mut t = Target::show(model, child);
        if desktop && model.split_children() {
            t.split_parent = model.thread(child).and_then(|c| c.parent_id.clone());
        }
        self.go(t)
    }

    /// Click on an Active row: open the *parent* scrolled to the highlight,
    /// with a flash — not the child (SPEC §6.5, deliberate UX experiment).
    /// Roots in Active (a finished root) open themselves.
    pub fn open_from_active(&mut self, model: &Model, thread: &str) -> Target {
        match model.thread(thread).and_then(|t| t.parent_id.clone()) {
            Some(parent) => {
                let mut t = Target::show(model, &parent);
                t.scroll_to_highlight = Some(thread.to_string());
                self.go(t)
            }
            None => self.open(model, thread),
        }
    }

    /// Up: the parent, scrolled to this thread's highlight. From a main
    /// line (SPEC §6.2d), as from the thread it is opened from.
    pub fn up(&mut self, model: &Model) -> Option<Target> {
        let cur = crate::view::main_top(model, self.focus.as_deref()?);
        let parent = model.thread(&cur)?.parent_id.clone()?;
        let mut t = Target::show(model, &parent);
        t.scroll_to_highlight = Some(cur);
        Some(self.go(t))
    }

    /// After Branch: the new child with the composer focused (before the
    /// first message is sent the daemon already has the child).
    pub fn after_fork(&mut self, model: &Model, child: &str, desktop: bool) -> Target {
        let mut t = self.open_child(model, child, desktop);
        t.focus_composer = true;
        t
    }

    /// After sending in a fresh branch: with "Return to parent after
    /// sending" on, jump back to the parent at the highlight.
    pub fn after_send_in_branch(&mut self, model: &Model, child: &str) -> Option<Target> {
        if !model.return_to_parent() {
            return None;
        }
        let parent = model.thread(child)?.parent_id.clone()?;
        let mut t = Target::show(model, &parent);
        t.scroll_to_highlight = Some(child.to_string());
        Some(self.go(t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::*;

    fn model() -> Model {
        let mut m = Model::new();
        put(&mut m, thread("root", None));
        let mut a = child("a", "root", "m", 0, 1, "q");
        a.unread = true;
        put(&mut m, a);
        m
    }

    #[test]
    fn active_opens_parent_at_highlight() {
        let m = model();
        let mut n = Nav::default();
        let t = n.open_from_active(&m, "a");
        assert_eq!(t.focus, "root");
        assert_eq!(t.scroll_to_highlight.as_deref(), Some("a"));
        assert!(
            !t.requests
                .contains(&ClientMsg::MarkRead { thread: "a".into() }),
            "the child stays unread until opened"
        );
    }

    #[test]
    fn open_child_marks_read_and_splits() {
        let m = model();
        let mut n = Nav::default();
        let t = n.open_child(&m, "a", true);
        assert_eq!(t.split_parent.as_deref(), Some("root"));
        assert!(
            t.requests
                .contains(&ClientMsg::MarkRead { thread: "a".into() })
        );
        let t = n.up(&m).unwrap();
        assert_eq!(
            (t.focus.as_str(), t.scroll_to_highlight.as_deref()),
            ("root", Some("a"))
        );
        assert!(n.up(&m).is_none(), "root has no parent");
    }

    #[test]
    fn return_to_parent_after_send() {
        let mut m = model();
        let mut n = Nav::default();
        assert_eq!(n.after_send_in_branch(&m, "a").unwrap().focus, "root");
        m.settings = vec![("return_to_parent".into(), "false".into())];
        assert!(n.after_send_in_branch(&m, "a").is_none());
    }
}
