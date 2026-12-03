//! Starting desktop windows (`burrow-ui`) from the daemon: the tray's
//! entries, and intents no open window can take (REVIEW-SPEC §7).

use std::path::PathBuf;

/// Starts `burrow-ui` with `args`. `activation_token`: the Wayland
/// activation token of the click that asked for it, so the window takes the
/// focus.
pub fn open_window(args: &[String], activation_token: Option<String>) {
    let mut cmd = std::process::Command::new(ui_bin());
    cmd.args(args);
    if let Some(t) = activation_token {
        cmd.env("XDG_ACTIVATION_TOKEN", t);
    }
    match cmd.spawn() {
        // Reaped on its own thread, so a closed window leaves no zombie.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => tracing::warn!("can't start burrow-ui: {e}"),
    }
}

/// burrow-ui next to this binary (where the installer puts both), else PATH.
fn ui_bin() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("burrow-ui")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| "burrow-ui".into())
}
