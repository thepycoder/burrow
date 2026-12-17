//! `burrowd remote-up`: the remote half of "connect to a host over SSH".
//!
//! The desktop app uploads a `burrowd` to `~/.local/share/burrow/bin/` on the
//! host (named after a hash of its bytes, so a new build is a new file) and
//! runs `burrowd-<hash> remote-up` there over SSH. This makes sure a daemon
//! serves the host's configured address, starting one in the background when
//! none does, and prints one line of JSON ([`Report`]) with what the app
//! needs to reach it through an SSH tunnel (address, token) and how each
//! agent CLI looks on that host.
//!
//! A daemon already listening is kept when it's this binary or one the user
//! installed themselves (not one of ours), so a host's own Burrow keeps
//! running. One started from an older uploaded build is stopped and replaced:
//! its running turns are cut off, and continue when asked (as after any
//! restart).

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use burrow_adapter::AgentAdapter;

use crate::config;

pub use burrow_protocol::remote::{BIN_DIR, BIN_PREFIX, Backend, MARK, Report};

/// Makes sure a daemon serves `data_dir`'s configured address and reports.
/// Call [`extend_path`] first, before the runtime starts.
pub async fn up(data_dir: &Path) -> Result<Report> {
    let (file, _) = config::load_or_create(data_dir)?;
    let listen: SocketAddr = file
        .listen
        .parse()
        .with_context(|| format!("bad listen address {:?} in config.toml", file.listen))?;
    let me = std::env::current_exe().context("finding this program")?;
    let mut started = false;
    let mut foreign = None;
    match listener(listen) {
        Some(Some(exe)) if same_file(&exe, &me) => {}
        Some(Some(exe)) if is_ours(&exe, &me) => {
            // An older uploaded build: replace it.
            stop_listener(listen)?;
            start(data_dir, &me)?;
            started = true;
        }
        Some(other) => {
            foreign = Some(other.map_or_else(|| "unknown".into(), |p| p.display().to_string()));
        }
        None => {
            start(data_dir, &me)?;
            started = true;
        }
    }
    if started {
        wait_until(|| accepts(listen), Duration::from_secs(20)).with_context(|| {
            format!(
                "burrowd didn't start listening on {listen}; see {}",
                log_path().display()
            )
        })?;
    }
    if foreign.is_none() {
        prune_builds(&me);
    }
    let file = config::load(data_dir)?.unwrap_or(file);
    Ok(Report {
        protocol: burrow_protocol::PROTOCOL_VERSION,
        listen: file.listen.clone(),
        token: file.token.clone(),
        started,
        foreign,
        host: hostname(),
        backends: backends(data_dir).await,
    })
}

/// How each agent CLI looks here: installed, version, signed in.
pub async fn backends(data_dir: &Path) -> Vec<Backend> {
    let file = config::load(data_dir).ok().flatten();
    let claude = burrow_adapter::claude::ClaudeAdapter::new(Default::default());
    let mut copilot_cfg = burrow_adapter::copilot::CopilotConfig::default();
    if let Some(b) = file
        .as_ref()
        .and_then(|f| f.copilot.as_ref())
        .and_then(|c| c.bin.clone())
    {
        copilot_cfg.bin = b;
    }
    let copilot = burrow_adapter::copilot::CopilotAdapter::new(copilot_cfg);
    let mut codex_cfg = burrow_adapter::codex::CodexConfig::default();
    if let Some(b) = file
        .as_ref()
        .and_then(|f| f.codex.as_ref())
        .and_then(|c| c.bin.clone())
    {
        codex_cfg.bin = b;
    }
    let codex = burrow_adapter::codex::CodexAdapter::new(codex_cfg);
    let mut agy_cfg = burrow_adapter::antigravity::AntigravityConfig::default();
    if let Some(b) = file
        .as_ref()
        .and_then(|f| f.antigravity.as_ref())
        .and_then(|c| c.bin.clone())
    {
        agy_cfg.bin = b;
    }
    let agy = burrow_adapter::antigravity::AntigravityAdapter::new(agy_cfg);
    let mut oc_cfg = burrow_adapter::opencode::OpencodeConfig::default();
    if let Some(b) = file
        .as_ref()
        .and_then(|f| f.opencode.as_ref())
        .and_then(|c| c.bin.clone())
    {
        oc_cfg.bin = b;
    }
    let oc = burrow_adapter::opencode::OpencodeAdapter::new(oc_cfg);
    let (a, b, c, d, e) = tokio::join!(
        report("claude", &claude.cfg.bin, &claude),
        report("copilot", &copilot.cfg.bin, &copilot),
        report("codex", &codex.cfg.bin, &codex),
        report("antigravity", &agy.cfg.bin, &agy),
        report("opencode", &oc.cfg.bin, &oc),
    );
    vec![a, b, c, d, e]
}

async fn report(name: &str, bin: &Path, adapter: &dyn AgentAdapter) -> Backend {
    let installed = burrow_adapter::installed(bin);
    let st = if installed {
        Some(adapter.check().await)
    } else {
        None
    };
    Backend {
        name: name.into(),
        bin: bin.display().to_string(),
        installed,
        version: st.as_ref().and_then(|s| s.version.clone()),
        signed_in: st.as_ref().and_then(|s| s.logged_in),
        problems: st.map(|s| s.problems).unwrap_or_default(),
    }
}

/// `~/.local/state/burrow/burrowd.log`, as the desktop launcher uses.
pub fn log_path() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("burrow")
        .join("burrowd.log")
}

/// Starts `me serve` detached from this SSH session, logging to
/// [`log_path`]. The environment (with the `PATH` of [`extend_path`]) is
/// passed on, so the daemon finds the agent CLIs.
fn start(data_dir: &Path, me: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let log = log_path();
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("opening {}", log.display()))?;
    let mut cmd = if which("setsid").is_some() {
        let mut c = Command::new("setsid");
        c.arg("-f").arg(me);
        c
    } else {
        Command::new(me)
    };
    cmd.arg("--data-dir")
        .arg(data_dir)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        // Out of the SSH session's process group, so its end doesn't take
        // the daemon along.
        .process_group(0);
    let mut child = cmd.spawn().context("starting burrowd")?;
    // `setsid -f` exits at once; a direct child is left to run.
    if which("setsid").is_some() {
        let _ = child.wait();
    }
    Ok(())
}

/// Stops the daemon listening on `addr` (SIGTERM, which ends it cleanly)
/// and waits for it to exit.
fn stop_listener(addr: SocketAddr) -> Result<()> {
    let Some(pid) = listener_pid(addr.port()) else {
        bail!("can't find the process listening on {addr}");
    };
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
    // Gone, not just closed its port: it may still write its database.
    let proc = PathBuf::from(format!("/proc/{pid}"));
    wait_until(|| !proc.exists(), Duration::from_secs(15))
        .with_context(|| format!("the old burrowd (pid {pid}) didn't stop"))
}

/// Whether something listens on `addr` and, if so, its program (when it's
/// ours to see: a process of this user).
fn listener(addr: SocketAddr) -> Option<Option<PathBuf>> {
    if !accepts(addr) {
        return None;
    }
    Some(listener_pid(addr.port()).and_then(exe_of))
}

fn accepts(addr: SocketAddr) -> bool {
    let addr = reachable(addr);
    TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

/// A wildcard listen address is reached over loopback.
pub fn reachable(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        let ip = if addr.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        };
        SocketAddr::new(ip, addr.port())
    } else {
        addr
    }
}

/// The process listening on TCP `port`: the socket's inode from
/// `/proc/net/tcp{,6}`, then the process holding it (`/proc/<pid>/fd`).
fn listener_pid(port: u16) -> Option<u32> {
    let inodes: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|f| std::fs::read_to_string(f).ok())
        .flat_map(|t| listening_inodes(&t, port))
        .collect();
    if inodes.is_empty() {
        return None;
    }
    let wanted: Vec<String> = inodes.iter().map(|i| format!("socket:[{i}]")).collect();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path())
                && wanted.iter().any(|w| target.as_os_str() == w.as_str())
            {
                return Some(pid);
            }
        }
    }
    None
}

/// Inodes of sockets listening (state `0A`) on `port` in a
/// `/proc/net/tcp` table.
fn listening_inodes(table: &str, port: u16) -> Vec<String> {
    table
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let local = f.get(1)?;
            let p = u16::from_str_radix(local.rsplit(':').next()?, 16).ok()?;
            (p == port && f.get(3) == Some(&"0A")).then(|| f.get(9).map(|s| s.to_string()))?
        })
        .collect()
}

fn exe_of(pid: u32) -> Option<PathBuf> {
    let p = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    // A program replaced since it started reads "<path> (deleted)".
    let s = p.to_string_lossy();
    Some(PathBuf::from(s.strip_suffix(" (deleted)").unwrap_or(&s)))
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || a.canonicalize()
            .ok()
            .is_some_and(|a| b.canonicalize().ok() == Some(a))
}

/// An uploaded build: `burrowd-<hash>` in the same folder as this one.
fn is_ours(exe: &Path, me: &Path) -> bool {
    exe.parent() == me.parent()
        && exe
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(BIN_PREFIX))
}

/// Deletes the other uploaded builds beside this one (none is running:
/// the one that was has just been replaced).
fn prune_builds(me: &Path) {
    let Some(dir) = me.parent() else { return };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p != me && is_ours(&p, me) {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn wait_until(mut ok: impl FnMut() -> bool, limit: Duration) -> Result<()> {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("timed out")
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Adds the folders agent CLIs are usually installed in to `PATH` (an SSH
/// command's shell often sets less than a terminal's): `~/.local/bin`,
/// npm's, bun's, volta's, the newest nvm Node, Claude Code's own. Only
/// while no other thread runs (it sets the environment).
pub fn extend_path() {
    let Some(home) = dirs::home_dir() else { return };
    let mut extra: Vec<PathBuf> = [
        ".local/bin",
        ".claude/local",
        ".npm-global/bin",
        ".bun/bin",
        ".volta/bin",
        ".cargo/bin",
        ".local/share/gh/copilot",
    ]
    .iter()
    .map(|d| home.join(d))
    .collect();
    if let Ok(versions) = std::fs::read_dir(home.join(".nvm/versions/node")) {
        let mut v: Vec<PathBuf> = versions.flatten().map(|e| e.path()).collect();
        v.sort_by_key(|p| node_version(p));
        if let Some(newest) = v.pop() {
            extra.push(newest.join("bin"));
        }
    }
    extra.push("/usr/local/bin".into());
    // What a terminal on this host would have (rc files that set PATH only
    // for interactive shells, like nvm's, included).
    extra.extend(login_shell_path());
    let current: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let mut all = current.clone();
    for d in extra {
        if d.is_dir() && !all.contains(&d) {
            all.push(d);
        }
    }
    if all != current
        && let Ok(joined) = std::env::join_paths(all)
    {
        // SAFETY: called from `main` before any other thread exists (the
        // login shell's reader thread has finished or is blocked in read).
        unsafe { std::env::set_var("PATH", joined) };
    }
}

/// `PATH` as the user's interactive login shell sets it, or nothing when
/// that shell doesn't answer within a few seconds.
fn login_shell_path() -> Vec<PathBuf> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    const MARK: &str = "__BURROW_PATH__";
    let Some(shell) = std::env::var_os("SHELL").filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let fish = Path::new(&shell).file_name().is_some_and(|n| n == "fish");
    let print = if fish {
        format!("printf '\\n{MARK}%s\\n' (string join : $PATH)")
    } else {
        format!("printf '\\n{MARK}%s\\n' \"$PATH\"")
    };
    let Ok(mut child) = Command::new(&shell)
        .args(["-l", "-i", "-c", &print])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let mut out = child.stdout.take().expect("piped");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let got = rx.recv_timeout(Duration::from_secs(8)).unwrap_or_default();
    let _ = child.kill();
    let _ = child.wait();
    got.lines()
        .find_map(|l| l.strip_prefix(MARK))
        .map(|p| std::env::split_paths(p.trim()).collect())
        .unwrap_or_default()
}

/// `.../v20.11.1` → (20, 11, 1).
fn node_version(p: &Path) -> (u32, u32, u32) {
    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mut it = n
        .trim_start_matches('v')
        .split('.')
        .map(|x| x.parse().unwrap_or(0));
    (
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_listening_sockets_by_port() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:1EC6 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 123456 1 0000000000000000 100 0 0 10 0\n   1: 0100007F:1EC6 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 999 1 0000000000000000 100 0 0 10 0\n   2: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 777 1 0000000000000000 100 0 0 10 0\n";
        assert_eq!(listening_inodes(table, 7878), vec!["123456".to_string()]);
        assert_eq!(listening_inodes(table, 22), vec!["777".to_string()]);
        assert!(listening_inodes(table, 80).is_empty());
    }

    #[test]
    fn uploaded_builds_are_ours() {
        let me = Path::new("/h/.local/share/burrow/bin/burrowd-aaa");
        assert!(is_ours(
            Path::new("/h/.local/share/burrow/bin/burrowd-bbb"),
            me
        ));
        assert!(!is_ours(Path::new("/h/.local/bin/burrowd"), me));
        assert!(!is_ours(Path::new("/h/.local/share/burrow/bin/other"), me));
    }

    #[test]
    fn newest_node_sorts_last() {
        let mut v = [
            PathBuf::from("/n/v9.9.9"),
            PathBuf::from("/n/v20.1.0"),
            PathBuf::from("/n/v18.20.4"),
        ];
        v.sort_by_key(|p| node_version(p));
        assert_eq!(v.last().unwrap(), Path::new("/n/v20.1.0"));
    }

    #[test]
    fn wildcard_listens_are_reached_over_loopback() {
        let a: SocketAddr = "0.0.0.0:7878".parse().unwrap();
        assert_eq!(reachable(a), "127.0.0.1:7878".parse().unwrap());
        let b: SocketAddr = "100.1.2.3:7878".parse().unwrap();
        assert_eq!(reachable(b), b);
    }
}
