//! Desktop entry point.
//!
//!   burrow-ui                       # connect to burrowd on 127.0.0.1:7878 (token from its config.toml)
//!   burrow-ui --addr host:port --token T
//!   burrow-ui --remote <ssh host>   # a host's burrowd over SSH, installed and started as needed
//!   burrow-ui --profile work        # a work window (with `[work]` in burrowd's config.toml)
//!   burrow-ui --demo                # canned content, no daemon
//!   burrow-ui --snap out.png --scene demo   # headless screenshot (Rune tooling)
//!   burrow-ui --live --realtime --at 3 --settle --snap out.png --addr …  # screenshot against a daemon

#[cfg(not(target_arch = "wasm32"))]
mod conn;
#[cfg(not(target_arch = "wasm32"))]
mod remote;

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
    // rune::App; only connect when we're a real interactive window, or when
    // `--live` asks for it (e.g. `--live --realtime --at 3 --snap out.png`
    // screenshots the app against a running daemon).
    let live = args.iter().any(|a| a == "--live");
    let tooling = !live
        && args
            .iter()
            .any(|a| a == "--snap" || a == "--tree" || a == "--script");
    let demo = args.iter().any(|a| a == "--demo");

    // Wayland app_id / X11 WM_CLASS: matches burrow.desktop (or
    // burrow-work.desktop for a work window), so the desktop shows that
    // launcher's name and icon and keeps the two apart in the task bar.
    let work = arg("--profile").as_deref() == Some("work");
    rune::set_app_id(if work { "burrow-work" } else { "burrow" });
    // A recording in progress stops with the app (and its file goes).
    let app = rune::App::new(burrow_ui::spec()).on_quit(|s, _| s.cancel_dictation());
    let handle = app.handle();
    let app = if demo || !tooling {
        app.init(move || {
            let mut s = burrow_ui::State::default();
            s.editors = burrow_ui::editor::Editors::detect();
            if demo {
                burrow_ui::demo::load(&mut s);
            }
            s
        })
    } else {
        app
    };
    // The map window, beside this one (docs/CANVAS.md).
    #[cfg(feature = "canvas")]
    let app = burrow_canvas::attach(app, handle.clone(), burrow_ui::map::HOOKS);
    // The navigator window, beside this one (docs/NAVIGATOR.md).
    #[cfg(feature = "navigator")]
    let app = burrow_navigator::attach(app, handle.clone(), burrow_ui::navigator::HOOKS);
    let remote_host = arg("--remote").filter(|h| !h.is_empty());
    if let Some(host) = remote_host.filter(|_| !tooling && !demo) {
        burrow_ui::hosts::remember(&host);
        remote::spawn(host, handle);
    } else if !tooling && !demo {
        let addr = arg("--addr").unwrap_or_else(|| "127.0.0.1:7878".into());
        let token = arg("--token")
            .or_else(conn::token_from_config)
            .unwrap_or_default();
        conn::spawn(addr, token, work, handle);
    }
    app.run();
}

#[cfg(target_arch = "wasm32")]
fn main() {}
