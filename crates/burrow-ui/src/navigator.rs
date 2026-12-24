//! The navigator window (crates/burrow-navigator, docs/NAVIGATOR.md), with
//! the `navigator` feature: what it reads of this window and how it acts on it.

use burrow_client::Model;
use burrow_navigator::{Action, Hooks};
use burrow_protocol::ClientMsg;
use rune::Tx;

use crate::State;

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
    }
}

pub const HOOKS: Hooks<State> = Hooks {
    model,
    focused,
    dark,
    send,
    act,
};
