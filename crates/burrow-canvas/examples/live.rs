//! The map alone, on what a running burrowd holds (a hobby window's side
//! when work windows are on), for looking at it and for screenshots:
//!
//!   cargo run --example live -- --addr 127.0.0.1:7878 --token T [--wait 30]
//!       [--focus THREAD] [--group "Topic name"] [--scale 0.8]
//!       [--snap out.png --size 1400x900 --settle]   # Rune's tooling
//!
//! `--wait` collects gists that long first (the daemon writes them while
//! someone looks); `--group` starts zoomed in on that topic.

use std::time::{Duration, Instant};

use burrow_canvas::feed;
use burrow_canvas::layout::{Camera, Places};
use burrow_canvas::{Canvas, spec};
use burrow_client::Model;
use burrow_protocol::{ClientEnvelope, ClientMsg, ServerEvent, ServerMsg};
use tungstenite::Message;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let addr = arg("--addr").unwrap_or_else(|| "127.0.0.1:7878".into());
    let token = arg("--token").unwrap_or_default();
    let wait: u64 = arg("--wait").and_then(|w| w.parse().ok()).unwrap_or(2);
    let (mut ws, _) =
        tungstenite::connect(format!("ws://{addr}/ws?token={token}")).expect("connect");
    let mut model = Model::new();
    let send = |ws: &mut tungstenite::WebSocket<_>, msg: ClientMsg| {
        let env = ClientEnvelope { req: Some(1), msg };
        ws.send(Message::text(serde_json::to_string(&env).unwrap()))
            .unwrap();
    };
    let mut asked = false;
    let until = Instant::now() + Duration::from_secs(wait);
    if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
        s.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
    }
    while Instant::now() < until || !model.connected {
        if wait == 0 && model.connected {
            break;
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                if let Ok(m) = serde_json::from_str::<ServerMsg>(&t) {
                    model.apply_event(&m.event);
                    if let ServerEvent::Gists { gists } = &m.event {
                        eprintln!("gists: +{} ({} in all)", gists.len(), model.gists.len());
                    }
                }
                if model.connected && !asked && wait > 0 {
                    asked = true;
                    send(&mut ws, ClientMsg::WatchGists { on: true });
                }
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("{e}"),
        }
    }
    let now = rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let feed = feed::build(&model, arg("--focus").as_deref(), Some(true), now);
    let mut places = Places::default();
    places.assign(&feed);
    let layout = burrow_canvas::layout::layout(&feed, &places);
    if let Some(name) = arg("--group") {
        let key = feed
            .groups
            .iter()
            .find(|g| g.name == name)
            .map(|g| g.key.clone());
        if let Some(g) = key.and_then(|k| layout.group(&k).cloned()) {
            let scale = arg("--scale").and_then(|s| s.parse().ok()).unwrap_or(0.8);
            places.camera = Some(Camera {
                scale,
                center: g.center,
            });
        }
    } else if let Some(scale) = arg("--scale").and_then(|s| s.parse().ok()) {
        places.camera = Some(Camera {
            scale,
            center: [0.0, 0.0],
        });
    }
    let mut c = Canvas::new(places).with_actions(Model::new(), |a| eprintln!("asked: {a:?}"));
    c.set_feed(feed);
    rune::App::new(spec()).init(move || c).run();
}
