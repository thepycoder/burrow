//! Desktop entry point.
//!
//!   burrow-ui                       # connect to burrowd on 127.0.0.1:7878 (token from its config.toml)
//!   burrow-ui --addr host:port --token T
//!   burrow-ui --demo                # canned content, no daemon
//!   burrow-ui --snap out.png --scene demo   # headless screenshot (Rune tooling)

#[cfg(not(target_arch = "wasm32"))]
mod conn;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    // Rune's own tooling flags (--snap, --scene, --tree, ...) are handled by
    // rune::App; only connect when we're a real interactive window.
    let tooling = args
        .iter()
        .any(|a| a == "--snap" || a == "--tree" || a == "--script");
    let demo = args.iter().any(|a| a == "--demo");

    let app = rune::App::new(burrow_ui::spec());
    let handle = app.handle();
    let app = if demo {
        app.init(|| {
            let mut s = burrow_ui::State::default();
            burrow_ui::demo::load(&mut s);
            s
        })
    } else {
        app
    };
    if !tooling && !demo {
        let addr = arg("--addr").unwrap_or_else(|| "127.0.0.1:7878".into());
        let token = arg("--token")
            .or_else(conn::token_from_config)
            .unwrap_or_default();
        conn::spawn(addr, token, handle);
    }
    app.run();
}

#[cfg(target_arch = "wasm32")]
fn main() {}
