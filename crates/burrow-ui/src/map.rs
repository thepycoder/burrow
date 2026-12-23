//! The map window (crates/burrow-canvas, docs/CANVAS.md), with the
//! `canvas` feature: what it reads of this window and how it acts on it.

use burrow_canvas::{Action, Hooks};
use burrow_client::Model;
use burrow_protocol::ClientMsg;
use rune::Tx;

use crate::{State, TopicForm};

fn model(s: &State) -> &Model {
    &s.model
}

fn focused(s: &State) -> Option<&str> {
    s.focused()
}

fn dark(s: &State) -> Option<bool> {
    match s.model.setting(burrow_protocol::settings::THEME) {
        "light" => Some(false),
        "system" => None,
        _ => Some(true),
    }
}

fn send(s: &mut State, m: ClientMsg) {
    s.send(m);
}

fn act(s: &mut State, a: Action, tx: &mut Tx) {
    match a {
        Action::Open(id) => s.open(&id, tx),
        Action::Send(m) => {
            s.send(m);
        }
        Action::NewTopic(id) => s.name_topic(TopicForm::New(Some(id)), tx),
    }
}

pub const HOOKS: Hooks<State> = Hooks {
    model,
    focused,
    dark,
    send,
    act,
};
