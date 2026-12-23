use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use burrow_adapter::AgentAdapter;
use burrowd::{Daemon, DaemonConfig};
use burrowd::{config, dictation};
use clap::{Parser, Subcommand};

#[cfg(target_os = "linux")]
mod tray;

#[derive(Parser)]
#[command(
    name = "burrowd",
    version,
    about = "Burrow daemon: Claude Code, but branching"
)]
struct Cli {
    /// Data directory (burrow.db, config.toml). Default: $BURROW_DATA_DIR or ~/.local/share/burrow
    #[arg(long, global = true, env = "BURROW_DATA_DIR")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon (default).
    Serve {
        /// Listen address. Default from config.toml (127.0.0.1:7878). Use your
        /// Tailscale IP to reach it from a phone.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// Serve the web build of the UI from this directory.
        #[arg(long)]
        web_root: Option<PathBuf>,
        /// `claude` binary (or fake-claude for testing).
        #[arg(long, env = "BURROW_CLAUDE_BIN")]
        claude_bin: Option<PathBuf>,
        /// `copilot` binary (GitHub Copilot CLI). Default: `copilot` on PATH,
        /// else the copy `gh copilot` downloaded.
        #[arg(long, env = "BURROW_COPILOT_BIN")]
        copilot_bin: Option<PathBuf>,
        /// Turn the GitHub Copilot backend off (no Copilot sessions, no
        /// mirroring of ~/.copilot).
        #[arg(long)]
        no_copilot: bool,
        /// `codex` binary (OpenAI Codex CLI). Default: `codex` on PATH.
        #[arg(long, env = "BURROW_CODEX_BIN")]
        codex_bin: Option<PathBuf>,
        /// Turn the Codex backend off (no Codex sessions, no mirroring of
        /// ~/.codex).
        #[arg(long)]
        no_codex: bool,
        /// `agy` binary (Google Antigravity CLI). Default: `agy` on PATH,
        /// else ~/.local/bin/agy.
        #[arg(long, env = "BURROW_AGY_BIN")]
        agy_bin: Option<PathBuf>,
        /// Turn the Google Antigravity backend off (no Antigravity sessions,
        /// no mirroring of ~/.gemini/antigravity-cli).
        #[arg(long)]
        no_antigravity: bool,
        /// `opencode` binary. Default: `opencode` on PATH, else
        /// ~/.opencode/bin/opencode.
        #[arg(long, env = "BURROW_OPENCODE_BIN")]
        opencode_bin: Option<PathBuf>,
        /// Turn the OpenCode backend off (no OpenCode sessions, no
        /// mirroring of its database).
        #[arg(long)]
        no_opencode: bool,
        /// Don't give sessions the burrow_tree MCP tools.
        #[arg(long)]
        no_mcp: bool,
        /// Show a system tray icon (StatusNotifierItem, e.g. KDE Plasma) while
        /// the daemon runs, to open a window or stop the daemon.
        #[cfg(target_os = "linux")]
        #[arg(long)]
        tray: bool,
    },
    /// Print the access token and connection URL (with --qr, as a QR code).
    Token {
        #[arg(long)]
        qr: bool,
        /// Generate a new token (invalidates connected clients).
        #[arg(long)]
        rotate: bool,
        /// Host to put in the URL (e.g. your Tailscale IP; the listen port is
        /// added unless it has one), or a whole base URL such as
        /// https://<machine>.<tailnet>.ts.net behind `tailscale serve`.
        #[arg(long)]
        host: Option<String>,
    },
    /// Check the `claude`, `copilot`, `codex`, `agy` and `opencode`
    /// installations (version, flags, sign-in) and dictation.
    Doctor {
        #[arg(long, env = "BURROW_CLAUDE_BIN")]
        claude_bin: Option<PathBuf>,
        #[arg(long, env = "BURROW_COPILOT_BIN")]
        copilot_bin: Option<PathBuf>,
        #[arg(long, env = "BURROW_CODEX_BIN")]
        codex_bin: Option<PathBuf>,
        #[arg(long, env = "BURROW_AGY_BIN")]
        agy_bin: Option<PathBuf>,
        #[arg(long, env = "BURROW_OPENCODE_BIN")]
        opencode_bin: Option<PathBuf>,
    },
    /// Make sure a daemon serves this host's configured address (starting
    /// one in the background if none does) and print, as one line of JSON,
    /// its address, token and how each agent CLI looks here. Run over SSH by
    /// the desktop app's "Connect to a remote host".
    RemoteUp,
    /// MCP server for one thread (spawned by the agent via its MCP config),
    /// or with `--agent` for an agent started outside Burrow.
    Mcp {
        #[arg(long, required_unless_present = "agent")]
        thread: Option<String>,
        /// The agent asking, when there is no thread: claude, codex, ...
        #[arg(long)]
        agent: Option<String>,
        /// Its profile, with `--agent`: work or hobby (default hobby).
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        claude_config_dir: Option<PathBuf>,
        #[arg(long)]
        copilot_home: Option<PathBuf>,
        #[arg(long)]
        codex_home: Option<PathBuf>,
        #[arg(long)]
        gemini_home: Option<PathBuf>,
        #[arg(long)]
        opencode_data_dir: Option<PathBuf>,
    },
}

/// `host` with `port` added unless it already names one (`100.1.2.3:7878`,
/// `[::1]:7878`); a bare IPv6 address gets its brackets.
fn host_port(host: &str, port: &str) -> String {
    if host.parse::<std::net::SocketAddr>().is_ok() {
        return host.to_string();
    }
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return format!("[{host}]:{port}");
    }
    match host.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            host.to_string()
        }
        _ => format!("{host}:{port}"),
    }
}

/// The link that opens the phone client: `base` is `scheme://host[:port]`.
fn url(base: &str, token: &str) -> String {
    format!("{}/?token={token}", base.trim_end_matches('/'))
}

/// Resolves on SIGTERM or SIGINT (Ctrl-C).
async fn shutdown_signal() {
    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::warn!("SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
    }
    tracing::info!("shutting down");
}

/// Most work runs in blocking tasks (parsing sessions, SQLite); the async
/// side only shuffles events, so a few workers are plenty on any machine.
const MAX_WORKERS: usize = 4;

fn main() -> anyhow::Result<()> {
    // Over SSH, PATH is often shorter than in a terminal: add the usual
    // places agent CLIs live, while this is still the only thread (the
    // daemon it starts inherits it).
    if std::env::args().any(|a| a == "remote-up") {
        burrowd::remote::extend_path();
    }
    // First, while this is the only thread. glibc raises its mmap threshold
    // to the size of the largest block freed (up to 32 MiB), and its trim
    // threshold to twice that: once a whole session file has been read,
    // later large buffers come from the heap, and the space they free stays
    // with the process (about 30 MB measured). A fixed threshold keeps big
    // buffers in their own mappings, which go back to the system when freed.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only changes allocator parameters; no other thread
    // exists yet to allocate concurrently.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_WORKERS);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let data_dir = cli.data_dir.unwrap_or_else(config::default_data_dir);
    let cmd = cli.cmd.unwrap_or(Cmd::Serve {
        listen: None,
        web_root: None,
        claude_bin: None,
        copilot_bin: None,
        no_copilot: false,
        codex_bin: None,
        no_codex: false,
        agy_bin: None,
        no_antigravity: false,
        opencode_bin: None,
        no_opencode: false,
        no_mcp: false,
        #[cfg(target_os = "linux")]
        tray: false,
    });

    if let Cmd::Mcp {
        thread,
        agent,
        profile,
        claude_config_dir,
        copilot_home,
        codex_home,
        gemini_home,
        opencode_data_dir,
    } = cmd
    {
        use burrowd::mcp::{Caller, Homes, McpServer};
        let caller = match (thread, agent) {
            (Some(t), _) => Caller::Thread(t),
            (None, Some(backend)) => {
                let work = match profile.as_deref() {
                    None | Some("hobby") => false,
                    Some("work") => true,
                    Some(p) => anyhow::bail!("--profile is work or hobby, not {p}"),
                };
                Caller::Agent { backend, work }
            }
            (None, None) => anyhow::bail!("give --thread or --agent"),
        };
        // stdout is the MCP channel: no logging there.
        let server = McpServer::new(
            caller,
            &data_dir,
            Homes {
                claude_config_dir,
                copilot_home,
                codex_home,
                gemini_home,
                opencode_data_dir,
            },
        );
        return server.run_stdio().await;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "burrowd=info,burrow_adapter=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    match cmd {
        Cmd::Serve {
            listen,
            web_root,
            claude_bin,
            copilot_bin,
            no_copilot,
            codex_bin,
            no_codex,
            agy_bin,
            no_antigravity,
            opencode_bin,
            no_opencode,
            no_mcp,
            #[cfg(target_os = "linux")]
            tray,
        } => {
            let (file, created) = config::load_or_create(&data_dir)?;
            let listen: SocketAddr = match listen {
                Some(l) => l,
                None => file.listen.parse().with_context(|| {
                    format!("bad listen address {:?} in config.toml", file.listen)
                })?,
            };
            let mut cfg = DaemonConfig::new(data_dir.clone());
            if let Some(b) = claude_bin {
                cfg.claude.bin = b;
            }
            let section = file.copilot.clone().unwrap_or_default();
            if !no_copilot && section.enabled != Some(false) {
                let mut c = burrow_adapter::copilot::CopilotConfig::default();
                // The flag (or BURROW_COPILOT_BIN), then config.toml, then PATH.
                if let Some(b) = copilot_bin.or(section.bin) {
                    c.bin = b;
                }
                cfg.copilot = Some(c);
            }
            let section = file.codex.clone().unwrap_or_default();
            if !no_codex && section.enabled != Some(false) {
                let mut c = burrow_adapter::codex::CodexConfig::default();
                // The flag (or BURROW_CODEX_BIN), then config.toml, then PATH.
                if let Some(b) = codex_bin.or(section.bin) {
                    c.bin = b;
                }
                cfg.codex = Some(c);
            }
            let section = file.antigravity.clone().unwrap_or_default();
            if !no_antigravity && section.enabled != Some(false) {
                let mut c = burrow_adapter::antigravity::AntigravityConfig::default();
                // The flag (or BURROW_AGY_BIN), then config.toml, then PATH.
                if let Some(b) = agy_bin.or(section.bin) {
                    c.bin = b;
                }
                cfg.antigravity = Some(c);
            }
            let section = file.opencode.clone().unwrap_or_default();
            if !no_opencode && section.enabled != Some(false) {
                let mut c = burrow_adapter::opencode::OpencodeConfig::default();
                // The flag (or BURROW_OPENCODE_BIN), then config.toml, then PATH.
                if let Some(b) = opencode_bin.or(section.bin) {
                    c.bin = b;
                }
                cfg.opencode = Some(c);
            }
            if !no_mcp {
                cfg.mcp_command = std::env::current_exe().ok();
            }
            cfg.access = file.access();
            if cfg.access.windows() {
                tracing::info!("work windows on (config.toml [work])");
            }
            let stt = dictation::from_env(file.dictation.as_ref());
            tracing::info!("dictation: {}", dictation::describe(&stt));
            cfg.dictation = stt.ok();
            cfg.usage = file.usage != Some(false);
            cfg.probe_models = true;
            let daemon = Daemon::start(cfg).await?;
            let status = daemon.check_backends().await;
            for p in &status.problems {
                tracing::warn!("{p}");
            }
            if let Some(v) = &status.version {
                tracing::info!("agent: {v}");
            }
            let token = file.token.clone();
            #[cfg(target_os = "linux")]
            let work_windows = file.work.is_some();
            // Fired by the tray's "Stop" item.
            let stop_requested = std::sync::Arc::new(tokio::sync::Notify::new());
            #[cfg(target_os = "linux")]
            let tray_stop = tray.then(|| stop_requested.clone());
            let on_bound = |addr| {
                #[cfg(target_os = "linux")]
                if let Some(stop) = tray_stop {
                    tokio::spawn(tray::spawn(addr, stop, work_windows));
                }
                tracing::info!("listening on http://{addr}  (data: {})", data_dir.display());
                if created {
                    eprintln!(
                        "\nFirst run. Open the UI with:\n  {}\n",
                        url(&format!("http://{addr}"), &token)
                    );
                }
            };
            let stop = async move {
                tokio::select! {
                    _ = shutdown_signal() => {}
                    _ = stop_requested.notified() => tracing::info!("stop requested from the tray; shutting down"),
                }
            };
            burrowd::server::serve_until(daemon, file.token, listen, web_root, on_bound, stop).await
        }
        Cmd::Token { qr, rotate, host } => {
            let (mut file, _) = config::load_or_create(&data_dir)?;
            if rotate {
                file.token = config::new_token();
                config::save(&data_dir, &file)?;
            }
            let port = file.listen.rsplit(':').next().unwrap_or("7878");
            let base = match host {
                // Behind a proxy such as `tailscale serve`: its URL as given.
                Some(h) if h.contains("://") => h,
                Some(h) => format!("http://{}", host_port(&h, port)),
                None => format!("http://{}", file.listen),
            };
            let u = url(&base, &file.token);
            println!("token: {}\nurl:   {u}", file.token);
            if qr {
                println!("{}", config::qr(&u));
            }
            Ok(())
        }
        Cmd::Doctor {
            claude_bin,
            copilot_bin,
            codex_bin,
            agy_bin,
            opencode_bin,
        } => {
            let mut cc = burrow_adapter::claude::ClaudeConfig::default();
            if let Some(b) = claude_bin {
                cc.bin = b;
            }
            let a = burrow_adapter::claude::ClaudeAdapter::new(cc);
            let st = a.check().await;
            println!(
                "claude version : {}",
                st.version.as_deref().unwrap_or("not found")
            );
            println!("version ok     : {}", st.version_ok);
            println!(
                "missing flags  : {}",
                if st.missing_flags.is_empty() {
                    "none".into()
                } else {
                    st.missing_flags.join(", ")
                }
            );
            println!(
                "signed in      : {}",
                st.logged_in
                    .map(|b| b.to_string())
                    .unwrap_or_else(|| "unknown".into())
            );
            println!("sessions dir   : {}", a.projects_dir().display());
            // The Copilot backend is optional: its problems are reported
            // but don't fail the check.
            let mut pc = burrow_adapter::copilot::CopilotConfig::default();
            let section = config::load(&data_dir)
                .ok()
                .flatten()
                .and_then(|f| f.copilot)
                .unwrap_or_default();
            if let Some(b) = copilot_bin.or(section.bin) {
                pc.bin = b;
            }
            let c = burrow_adapter::copilot::CopilotAdapter::new(pc);
            let cs = c.check().await;
            println!(
                "copilot        : {} ({})",
                cs.version.as_deref().unwrap_or("not found"),
                c.cfg.bin.display()
            );
            println!(
                "copilot signed in: {}",
                cs.logged_in
                    .map(|b| b.to_string())
                    .unwrap_or_else(|| "unknown".into())
            );
            println!("copilot sessions : {}", c.sessions_dir().display());
            for p in &cs.problems {
                println!("copilot note   : {p}");
            }
            // Codex too.
            let mut xc = burrow_adapter::codex::CodexConfig::default();
            let section = config::load(&data_dir)
                .ok()
                .flatten()
                .and_then(|f| f.codex)
                .unwrap_or_default();
            if let Some(b) = codex_bin.or(section.bin) {
                xc.bin = b;
            }
            let x = burrow_adapter::codex::CodexAdapter::new(xc);
            let xs = x.check().await;
            println!(
                "codex          : {} ({})",
                xs.version.as_deref().unwrap_or("not found"),
                x.cfg.bin.display()
            );
            println!(
                "codex signed in: {}",
                xs.logged_in
                    .map(|b| b.to_string())
                    .unwrap_or_else(|| "unknown".into())
            );
            println!("codex sessions : {}", x.sessions_dir().display());
            for p in &xs.problems {
                println!("codex note     : {p}");
            }
            // And Antigravity.
            let mut gc = burrow_adapter::antigravity::AntigravityConfig::default();
            let section = config::load(&data_dir)
                .ok()
                .flatten()
                .and_then(|f| f.antigravity)
                .unwrap_or_default();
            if let Some(b) = agy_bin.or(section.bin) {
                gc.bin = b;
            }
            let g = burrow_adapter::antigravity::AntigravityAdapter::new(gc);
            let gs = g.check().await;
            println!(
                "antigravity    : {} ({})",
                gs.version.as_deref().unwrap_or("not found"),
                g.cfg.bin.display()
            );
            println!("antigravity logs: {}", g.brain_dir().display());
            for p in &gs.problems {
                println!("antigravity note: {p}");
            }
            // And OpenCode.
            let mut oc = burrow_adapter::opencode::OpencodeConfig::default();
            let section = config::load(&data_dir)
                .ok()
                .flatten()
                .and_then(|f| f.opencode)
                .unwrap_or_default();
            if let Some(b) = opencode_bin.or(section.bin) {
                oc.bin = b;
            }
            let o = burrow_adapter::opencode::OpencodeAdapter::new(oc);
            let os = o.check().await;
            println!(
                "opencode       : {} ({})",
                os.version.as_deref().unwrap_or("not found"),
                o.cfg.bin.display()
            );
            println!("opencode db    : {}", o.db_path().display());
            for p in &os.problems {
                println!("opencode note  : {p}");
            }
            // Optional: never a problem, so it doesn't change the verdict.
            let file = config::load(&data_dir).unwrap_or_else(|e| {
                println!("config.toml    : {e:#}");
                None
            });
            let stt = dictation::from_env(file.as_ref().and_then(|f| f.dictation.as_ref()));
            println!("dictation      : {}", dictation::describe(&stt));
            if st.is_ok() {
                println!("\nOK");
                Ok(())
            } else {
                for p in &st.problems {
                    println!("problem: {p}");
                }
                std::process::exit(1)
            }
        }
        Cmd::RemoteUp => {
            let report = burrowd::remote::up(&data_dir).await?;
            println!(
                "{}{}",
                burrowd::remote::MARK,
                serde_json::to_string(&report)?
            );
            Ok(())
        }
        Cmd::Mcp { .. } => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_port_adds_the_port_only_when_missing() {
        use super::host_port;
        assert_eq!(host_port("100.1.2.3", "7878"), "100.1.2.3:7878");
        assert_eq!(host_port("100.1.2.3:7995", "7878"), "100.1.2.3:7995");
        assert_eq!(
            host_port("box.tail1234.ts.net", "7878"),
            "box.tail1234.ts.net:7878"
        );
        assert_eq!(host_port("box:9000", "7878"), "box:9000");
        assert_eq!(host_port("fd7a:115c::1", "7878"), "[fd7a:115c::1]:7878");
        assert_eq!(
            host_port("[fd7a:115c::1]:9000", "7878"),
            "[fd7a:115c::1]:9000"
        );
    }
}
