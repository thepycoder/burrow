//! Burrow UI on Rune (SPEC §6) — M0/M2 skeleton.
//!
//! All state logic lives in `burrow_client` (model, views, selection,
//! navigation). This crate renders it and maps input:
//! * [`State`] wraps `burrow_client::Model` + UI-only state (focus, composer,
//!   pending branch, current selection).
//! * [`view`] draws: left bar (Active + Trees), centre (breadcrumb,
//!   conversation with highlights, composer), right bar (cards).
//! * The connection (native: `conn.rs`; web: TODO) feeds `ServerMsg`s into
//!   [`State::apply`] via `AppHandle::update`, and drains [`State::outbox`].
//!
//! Status and the list of open UI tasks: HANDOFF.md.

pub mod demo;
mod ui;

use burrow_client::nav::{Nav, Target};
use burrow_client::selection::{self, Selection};
use burrow_client::{Cue, Model, Requests};
use burrow_protocol::{ClientMsg, ServerMsg, ThreadId};
use rune::{AppSpec, Cx, El, TextEdit, Tx};

/// The quote waiting for its first question (SPEC §6.2 step 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBranch {
    pub selection: Selection,
}

pub struct State {
    pub model: Model,
    pub nav: Nav,
    pub reqs: Requests,
    /// Frames go straight to the connection when one is attached...
    pub out: Option<std::sync::mpsc::Sender<String>>,
    /// ...and are kept here otherwise (tests, demo, before connecting).
    pub outbox: Vec<String>,
    pub composer: TextEdit,
    pub branch: Option<PendingBranch>,
    /// Validated selection under the floating Branch button.
    pub selection: Option<Selection>,
    /// Tooltip when a selection can't be branched.
    pub selection_hint: Option<&'static str>,
    /// Highlight (child id) to flash, and when the flash started.
    pub flash: Option<(ThreadId, rune::time::Instant)>,
    /// Requests whose Ack should navigate (req id → what to do).
    pub pending_nav: Vec<(u64, AfterAck)>,
    pub left_open: bool,
    pub status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterAck {
    /// A fork was sent from a branch composer.
    ForkSent,
    /// A new root session was created.
    NewRoot,
}

impl Default for State {
    fn default() -> Self {
        State {
            model: Model::new(),
            nav: Nav::default(),
            reqs: Requests::default(),
            out: None,
            outbox: Vec::new(),
            composer: TextEdit::new(""),
            branch: None,
            selection: None,
            selection_hint: None,
            flash: None,
            pending_nav: Vec::new(),
            left_open: true,
            status: "connecting…".into(),
        }
    }
}

impl State {
    pub fn focused(&self) -> Option<&str> {
        self.nav.focus.as_deref()
    }

    pub fn send(&mut self, msg: ClientMsg) -> u64 {
        let (req, json) = self.reqs.json(msg);
        match &self.out {
            Some(tx) => {
                if let Err(e) = tx.send(json) {
                    self.outbox.push(e.0);
                }
            }
            None => self.outbox.push(json),
        }
        req
    }

    pub fn go(&mut self, t: Target, tx: &mut Tx) {
        for r in t.requests.clone() {
            self.send(r);
        }
        self.selection = None;
        if let Some(child) = &t.scroll_to_highlight {
            tx.scroll_center(ui::highlight_key(child));
            self.flash = Some((child.clone(), rune::time::now()));
        }
    }

    /// Applies one daemon message (called from the connection).
    pub fn apply(&mut self, msg: &ServerMsg, tx: &mut Tx) {
        let cues = self.model.apply(msg);
        for c in cues {
            match c {
                Cue::Flash(child) => self.flash = Some((child, rune::time::now())),
                // TODO(UI): subtle sound when not focused and `model.sound()` (SPEC §6.7).
                Cue::Finished(_) | Cue::NeedsInput(_) | Cue::Failed(_) => {}
            }
        }
        if let burrow_protocol::ServerEvent::Ack {
            req: Some(r),
            thread,
        } = &msg.event
            && let Some(pos) = self.pending_nav.iter().position(|(q, _)| q == r)
        {
            let (_, what) = self.pending_nav.remove(pos);
            if let Some(id) = thread.clone() {
                let target = match what {
                    AfterAck::ForkSent => {
                        // "Return to parent after sending" (default on), else open the child.
                        self.nav
                            .after_send_in_branch(&self.model, &id)
                            .unwrap_or_else(|| self.nav.open_child(&self.model, &id, true))
                    }
                    AfterAck::NewRoot => self.nav.open(&self.model, &id),
                };
                self.go(target, tx);
            }
        }
        if let burrow_protocol::ServerEvent::Snapshot { .. } = &msg.event {
            self.status = String::new();
            // Re-open the focused thread after a reconnect.
            if let Some(f) = self.nav.focus.clone() {
                self.send(ClientMsg::OpenThread { thread: f });
            } else if let Some(first) = burrow_client::view::trees(&self.model).first() {
                let t = self.nav.open(&self.model, &first.thread.id);
                self.go(t, tx);
            }
        }
    }

    /// Composer submit: a branch's first question, or a message to the focused thread.
    pub fn submit(&mut self, tx: &mut Tx) {
        let text = self.composer.text.trim().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(b) = self.branch.take() {
            let req = selection::fork_request(&self.model, &b.selection, Some(&text));
            let r = self.send(req);
            self.pending_nav.push((r, AfterAck::ForkSent));
        } else if let Some(f) = self.focused().map(str::to_string) {
            self.send(ClientMsg::SendMessage { thread: f, text });
        }
        self.composer.clear();
        let _ = tx;
    }

    /// Branch button: open the pending branch (quote pinned, composer focused).
    pub fn start_branch(&mut self) {
        if let Some(sel) = self.selection.take() {
            self.branch = Some(PendingBranch { selection: sel });
        }
    }

    /// Explain this: fork immediately with the fixed question.
    pub fn explain(&mut self) {
        if let Some(sel) = self.selection.take() {
            let req = selection::fork_request(&self.model, &sel, None);
            let r = self.send(req);
            self.pending_nav.push((r, AfterAck::ForkSent));
        }
    }
}

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    ui::root(s, cx)
}

fn demo_scene(s: &mut State) {
    demo::load(s);
}

pub fn spec() -> AppSpec<State> {
    AppSpec {
        scenes: &[("demo", demo_scene)],
        ..AppSpec::new("Burrow", (1280.0, 800.0), State::default, view)
    }
}

/// Web entry point (WASM). The web transport is not written yet: see
/// HANDOFF.md ("web build").
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    rune::run(spec());
}
