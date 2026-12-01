//! Native WebSocket connection to burrowd on its own thread (blocking
//! tungstenite with a short read timeout so the outbox gets drained).
//! Reconnects with backoff; every (re)connect starts with a Snapshot.

use std::sync::mpsc;
use std::time::Duration;

use burrow_protocol::ServerMsg;
use burrow_ui::State;
use rune::AppHandle;
use tungstenite::Message;
use tungstenite::stream::MaybeTlsStream;

pub fn token_from_config() -> Option<String> {
    let dir = std::env::var_os("BURROW_DATA_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join("burrow")))?;
    let raw = std::fs::read_to_string(dir.join("config.toml")).ok()?;
    raw.lines()
        .find_map(|l| l.trim().strip_prefix("token"))
        .and_then(|rest| rest.split('"').nth(1))
        .map(str::to_string)
}

pub fn spawn(addr: String, token: String, app: AppHandle<State>) {
    let (out_tx, out_rx) = mpsc::channel::<String>();
    app.update(move |s, _| {
        // Anything queued before we attached goes out first.
        for f in s.outbox.drain(..) {
            let _ = out_tx.send(f);
        }
        s.out = Some(out_tx);
    });
    std::thread::Builder::new()
        .name("burrowd-ws".into())
        .spawn(move || {
            let mut backoff = Duration::from_millis(250);
            loop {
                match run(&addr, &token, &app, &out_rx) {
                    Ok(()) => backoff = Duration::from_millis(250),
                    Err(e) => {
                        let msg = format!("burrowd at {addr}: {e} — retrying");
                        app.update(move |s, _| {
                            s.model.disconnected();
                            s.status = msg;
                        });
                    }
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        })
        .expect("spawn connection thread");
}

fn run(
    addr: &str,
    token: &str,
    app: &AppHandle<State>,
    out: &mpsc::Receiver<String>,
) -> Result<(), String> {
    let url = format!("ws://{addr}/ws?token={token}");
    let (mut ws, _) = tungstenite::connect(&url).map_err(|e| e.to_string())?;
    if let MaybeTlsStream::Plain(s) = ws.get_mut() {
        // Short read timeout so outgoing frames are sent promptly.
        s.set_read_timeout(Some(Duration::from_millis(20)))
            .map_err(|e| e.to_string())?;
    }
    loop {
        while let Ok(frame) = out.try_recv() {
            ws.send(Message::Text(frame.into()))
                .map_err(|e| e.to_string())?;
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                let msg: ServerMsg = serde_json::from_str(&t).map_err(|e| e.to_string())?;
                app.update(move |s, tx| s.apply(&msg, tx));
            }
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
}
