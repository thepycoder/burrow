//! The navigator window on a made-up graph, for looking at it and for
//! screenshots:
//!
//!   cargo run -p burrow-navigator --example scene -- [--focus ssh-key]
//!       [--light] [--scope] [--snap out.png --size 560x900 --settle]   # Rune's tooling

use burrow_navigator::{Navigator, sample, spec};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let now = rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let dark = !args.iter().any(|a| a == "--light");
    let focus = arg("--focus").unwrap_or_else(|| "ssh-key".into());
    let mut feed = sample::feed(now, Some(&focus), Some(dark));
    if args.iter().any(|a| a == "--scope") {
        feed.state.as_mut().unwrap().scope.clear();
    }
    if args.iter().any(|a| a == "--busy") {
        let s = feed.state.as_mut().unwrap();
        s.busy = true;
        s.activity = Some("Reading \u{201c}Rocky PC won't boot\u{201d}\u{2026}".into());
    }
    let mut n = Navigator::with_actions(|a| eprintln!("asked: {a:?}"));
    n.set_feed(feed);
    rune::App::new(spec()).init(move || n).run();
}
