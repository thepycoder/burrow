//! Web transport (SPEC §6.10, M3): a `web_sys::WebSocket` to the burrowd that
//! served the page (same origin, so no CORS), with the token taken from the
//! page URL (`/?token=…`, as `burrowd serve` prints it). Reconnects with
//! backoff; every (re)connect starts with a fresh Snapshot.

use std::cell::RefCell;

use burrow_protocol::ServerMsg;
use rune::AppHandle;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{CloseEvent, MessageEvent, WebSocket};

use crate::State;

thread_local! {
    static SOCKET: RefCell<Option<WebSocket>> = const { RefCell::new(None) };
}

/// `State::out` on the web: sends on the open socket, or hands the frame back.
fn send(frame: String) -> Result<(), String> {
    SOCKET.with(|s| match &*s.borrow() {
        Some(ws) if ws.ready_state() == WebSocket::OPEN => {
            ws.send_with_str(&frame).map_err(|_| frame)
        }
        _ => Err(frame),
    })
}

/// `ws(s)://<host>/ws?token=<token from the page URL>`, and its profile.
fn url() -> Option<String> {
    let loc = web_sys::window()?.location();
    let scheme = if loc.protocol().ok()? == "https:" {
        "wss"
    } else {
        "ws"
    };
    let host = loc.host().ok()?;
    let search = loc.search().unwrap_or_default();
    let token = search
        .trim_start_matches('?')
        .split('&')
        .find_map(|kv| kv.strip_prefix("token="))
        .unwrap_or("");
    // A work window (`?profile=work`, docs/PROFILES.md).
    let work = search
        .trim_start_matches('?')
        .split('&')
        .any(|kv| kv == "profile=work");
    let profile = if work { "&profile=work" } else { "" };
    Some(format!("{scheme}://{host}/ws?token={token}{profile}"))
}

pub fn connect(app: AppHandle<State>) {
    open(app, 250);
}

fn open(app: AppHandle<State>, backoff_ms: i32) {
    let Some(url) = url() else { return };
    let ws = match WebSocket::new(&url) {
        Ok(ws) => ws,
        Err(_) => return retry(app, backoff_ms),
    };

    let a = app.clone();
    let onopen = Closure::<dyn FnMut()>::new(move || {
        a.update(|s, _| s.attach(Box::new(send)));
    });
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
    onopen.forget();

    let a = app.clone();
    let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
        let Some(t) = e.data().as_string() else {
            return;
        };
        match serde_json::from_str::<ServerMsg>(&t) {
            Ok(msg) => a.update_if(move |s, tx| s.apply(&msg, tx)),
            Err(err) => web_sys::console::warn_1(&format!("burrow: bad frame: {err}").into()),
        }
    });
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    onmessage.forget();

    let a = app.clone();
    let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |e: CloseEvent| {
        let reason = if e.code() == 1008 || e.reason().contains("token") {
            "burrowd refused the token in this page's URL (?token=…)".to_string()
        } else {
            format!("disconnected from burrowd ({}) — retrying", e.code())
        };
        a.update(move |s, _| {
            s.disconnected();
            s.out = None;
            s.status = reason;
        });
        SOCKET.with(|s| s.borrow_mut().take());
        retry(a.clone(), (backoff_ms * 2).min(5_000));
    });
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
    onclose.forget();

    SOCKET.with(|s| *s.borrow_mut() = Some(ws));
}

fn retry(app: AppHandle<State>, backoff_ms: i32) {
    let Some(win) = web_sys::window() else { return };
    let cb = Closure::once_into_js(move || open(app, backoff_ms));
    let _ =
        win.set_timeout_with_callback_and_timeout_and_arguments_0(cb.unchecked_ref(), backoff_ms);
}
