//! The tray icon (`burrowd serve --tray`): a StatusNotifierItem, the protocol
//! KDE Plasma's system tray speaks (and GNOME's AppIndicator extension), so a
//! daemon that outlives its window stays visible. Clicking it opens a window;
//! its menu also stops the daemon.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use ksni::TrayMethods;
use tokio::sync::Notify;

struct BurrowTray {
    /// Where burrow-ui should connect.
    addr: String,
    stop: Arc<Notify>,
    /// Work windows are on: the menu offers one (docs/PROFILES.md).
    work: bool,
}

impl BurrowTray {
    /// Always a new window, never a raise of an open one (SPEC D16).
    fn open_window(&self) {
        self.open(false)
    }

    /// A window; `work`: a work window.
    fn open(&self, work: bool) {
        // On Wayland a new window only takes focus with the activation token
        // of the click; KDE may deliver it just after the event.
        let token = ksni::current_xdg_activation_token().or_else(|| {
            std::thread::sleep(std::time::Duration::from_millis(1));
            ksni::current_xdg_activation_token()
        });
        let mut cmd = std::process::Command::new(ui_bin());
        cmd.arg("--addr").arg(&self.addr);
        if work {
            cmd.args(["--profile", "work"]);
        }
        if let Some(t) = token {
            cmd.env("XDG_ACTIVATION_TOKEN", t);
        }
        match cmd.spawn() {
            // Reaped on its own thread, so a closed window leaves no zombie.
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(e) => tracing::warn!("tray: can't start burrow-ui: {e}"),
        }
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

impl ksni::Tray for BurrowTray {
    fn id(&self) -> String {
        "burrow".into()
    }
    fn title(&self) -> String {
        "Burrow".into()
    }
    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }
    // A pixmap rather than an icon name: the name only resolves once the
    // tray host has rescanned the icon folders the installer created.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        ICONS.clone()
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Burrow".into(),
            description: format!("The daemon is running on {}", self.addr),
            ..Default::default()
        }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        self.open_window();
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{MenuItem, StandardItem};
        let mut items: Vec<MenuItem<Self>> = vec![
            StandardItem {
                label: "Open Burrow".into(),
                icon_name: "window-new".into(),
                activate: Box::new(|this: &mut Self| this.open_window()),
                ..Default::default()
            }
            .into(),
        ];
        if self.work {
            items.push(
                StandardItem {
                    label: "Open Burrow for work".into(),
                    icon_name: "window-new".into(),
                    activate: Box::new(|this: &mut Self| this.open(true)),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.extend([
            MenuItem::Separator,
            StandardItem {
                label: "Stop the Burrow daemon".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|this: &mut Self| this.stop.notify_one()),
                ..Default::default()
            }
            .into(),
        ]);
        items
    }
}

/// The app icon in a few sizes, as ARGB32 (rendered from
/// packaging/linux/burrow.svg).
static ICONS: LazyLock<Vec<ksni::Icon>> = LazyLock::new(|| {
    let img = image::load_from_memory_with_format(
        include_bytes!("../../../packaging/linux/burrow-128.png"),
        image::ImageFormat::Png,
    )
    .expect("embedded tray icon is a PNG");
    [16, 22, 24, 32, 48, 64, 128]
        .into_iter()
        .map(|size| {
            let mut data = img
                .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
                .into_rgba8()
                .into_vec();
            for px in data.as_chunks_mut::<4>().0 {
                px.rotate_right(1); // RGBA to ARGB
            }
            ksni::Icon {
                width: size as i32,
                height: size as i32,
                data,
            }
        })
        .collect()
});

/// Shows the tray icon until the process exits; `stop` fires when its menu
/// asks the daemon to stop. Without a session bus (a headless machine) it
/// logs why and the daemon carries on without one.
pub async fn spawn(listen: SocketAddr, stop: Arc<Notify>, work: bool) {
    // A wildcard listen address is reached over loopback.
    let addr = if listen.ip().is_unspecified() {
        SocketAddr::new(
            if listen.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            },
            listen.port(),
        )
    } else {
        listen
    };
    let tray = BurrowTray {
        addr: addr.to_string(),
        stop,
        work,
    };
    match tray.spawn().await {
        // The item stays up after its handle is dropped.
        Ok(_) => tracing::info!("tray icon shown"),
        Err(e) => tracing::warn!("no tray icon: {e}"),
    }
}
