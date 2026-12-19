//! A window on a remote host's burrowd, reached over SSH (`--remote <host>`).
//!
//! Everything happens with the system `ssh`, so the user's `~/.ssh/config`,
//! keys, agent and jump hosts apply, and nothing has to be set up on the
//! host beforehand:
//!
//! 1. One SSH command runs the uploaded `burrowd` there (`burrowd remote-up`,
//!    see `burrowd::remote`), which starts a daemon if none runs and reports
//!    its address, token, and how Claude Code, Copilot and Codex look there.
//!    The upload is named after a hash of the build, so a missing or older
//!    one is told apart by its name alone; then (2) comes first.
//! 2. The build for the host's CPU is sent over SSH's stdin.
//! 3. An `ssh -L` tunnel forwards a free local port to the daemon, which
//!    stays on the host's loopback; the window connects there.
//!
//! When the tunnel drops (sleep, network change, host reboot) it's all done
//! again, with backoff, on the same local port; the connection's own
//! reconnecting carries on from there.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use burrow_protocol::remote::{BIN_DIR, BIN_PREFIX, Report};
use burrow_ui::State;
use rune::AppHandle;

/// Starts the work above on its own thread; the window shows its progress
/// (`State::remote`) until the conversation list arrives.
pub fn spawn(host: String, app: AppHandle<State>) {
    let h = host.clone();
    app.update(move |s, tx| s.remote_started(&h, tx));
    std::thread::Builder::new()
        .name("burrow-remote".into())
        .spawn(move || supervise(&host, &app))
        .expect("spawn remote supervisor");
}

fn supervise(host: &str, app: &AppHandle<State>) {
    let mut port: Option<u16> = None;
    let mut connected = false;
    let mut backoff = Duration::from_secs(2);
    loop {
        match bring_up(host, app, port) {
            Ok((report, mut tunnel, p)) => {
                port = Some(p);
                backoff = Duration::from_secs(2);
                let token = report.token.clone();
                let host_ = host.to_string();
                app.update(move |s, _| s.remote_ready(&host_, report));
                if !connected {
                    connected = true;
                    crate::conn::spawn(format!("127.0.0.1:{p}"), token, false, app.clone());
                }
                let started = Instant::now();
                let why = tunnel_end(&mut tunnel);
                // A tunnel that held a while was fine: start over quickly.
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(1);
                }
                let note = format!("The SSH connection to {host} ended{why}. Reconnecting…");
                if std::env::var_os("BURROW_REMOTE_DEBUG").is_some() {
                    eprintln!("remote: {note}");
                }
                app.update(move |s, _| s.remote_progress(note, false));
            }
            Err(e) => {
                if std::env::var_os("BURROW_REMOTE_DEBUG").is_some() {
                    eprintln!("remote: failed: {e}");
                }
                let note = format!("{e}\n\nTrying again in {} s.", backoff.as_secs());
                app.update(move |s, _| s.remote_progress(note, true));
            }
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

/// Steps 1–3: a running daemon on `host` and a tunnel to it.
fn bring_up(
    host: &str,
    app: &AppHandle<State>,
    port: Option<u16>,
) -> Result<(Report, Child, u16), String> {
    let progress = |note: String| {
        if std::env::var_os("BURROW_REMOTE_DEBUG").is_some() {
            eprintln!("remote: {note}");
        }
        app.update(move |s, _| s.remote_progress(note, false))
    };
    progress(format!("Connecting to {host}…"));
    let build = Build::local()?;
    let report = match remote_up(host, &build.hash)? {
        Up::Report(r) => r,
        Up::Missing { os, arch } => {
            if os != "Linux" {
                return Err(format!(
                    "{host} runs {os}; Burrow runs its daemon on Linux hosts only."
                ));
            }
            let bin = build.for_arch(&arch)?;
            progress(format!("Installing burrowd on {host} ({arch})…"));
            upload(host, &bin, &build.hash)?;
            progress(format!("Starting burrowd on {host}…"));
            match remote_up(host, &build.hash)? {
                Up::Report(r) => r,
                Up::Missing { .. } => return Err(format!("The upload to {host} didn't stay.")),
            }
        }
    };
    progress(format!("Opening a tunnel to {host}…"));
    let target = remote_target(&report.listen)?;
    let (child, port) = tunnel(host, &target, port)?;
    Ok((report, child, port))
}

/// `ssh` with `extra` options and the ones every call here wants: no prompts (there's no
/// terminal to answer them in), none of the host's `RemoteCommand` or TTY
/// settings, and a dead connection noticed within a minute.
fn ssh(host: &str, extra: &[&str]) -> Command {
    let mut c = Command::new("ssh");
    c.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "RemoteCommand=none",
        "-o",
        "RequestTTY=no",
        "-o",
        "ConnectTimeout=20",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        // A shared connection's forwards outlive this process; ours must not.
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "LogLevel=ERROR",
    ]);
    c.args(extra);
    c.arg("--").arg(host);
    c
}

enum Up {
    Report(Report),
    /// This build isn't on the host yet: where it would run.
    Missing {
        os: String,
        arch: String,
    },
}

/// Runs the uploaded build's `remote-up` if it's there; else reports the
/// host's OS and CPU, for the upload.
fn remote_up(host: &str, hash: &str) -> Result<Up, String> {
    // `BURROW_REMOTE_DATA_DIR`: another data folder on the host (a second
    // Burrow there, or tests); its config.toml picks the port.
    let data = std::env::var("BURROW_REMOTE_DATA_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .map(|d| format!(" --data-dir {}", shell_quote(&d)))
        .unwrap_or_default();
    // sh, whatever the login shell (fish, say) makes of the command line.
    let script = format!(
        "B=\"$HOME/{BIN_DIR}/{BIN_PREFIX}{hash}\"; \
         if [ -x \"$B\" ]; then exec \"$B\"{data} remote-up; \
         else echo \"BURROW-MISSING $(uname -s) $(uname -m)\"; fi"
    );
    let out = ssh(host, &[])
        .arg("sh")
        .arg("-c")
        .arg(shell_quote(&script))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Couldn't run ssh: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Some(r) = Report::find(&stdout) {
        return Ok(Up::Report(r));
    }
    if let Some(rest) = stdout
        .lines()
        .find_map(|l| l.strip_prefix("BURROW-MISSING "))
    {
        let mut it = rest.split_whitespace();
        return Ok(Up::Missing {
            os: it.next().unwrap_or_default().to_string(),
            arch: it.next().unwrap_or_default().to_string(),
        });
    }
    Err(explain_failure(host, out.status.code(), &stderr, &stdout))
}

/// What went wrong, in terms of what to do about it.
fn explain_failure(host: &str, code: Option<i32>, stderr: &str, stdout: &str) -> String {
    let err = stderr.trim();
    if code == Some(255) {
        let hint = if err.contains("Permission denied") {
            "\n\nBurrow connects without prompting, so it needs key-based login: \
             check that `ssh {host}` works without a password (ssh-copy-id, or your agent)."
        } else if err.contains("Host key verification failed") {
            "\n\nThe host's key isn't known yet: run `ssh {host}` once in a terminal to accept it."
        } else {
            ""
        };
        return format!(
            "Couldn't connect to {host}: {err}{}",
            hint.replace("{host}", host)
        );
    }
    if err.contains("GLIBC") || err.contains("not found") && err.contains("lib") {
        // One line says it: "version `GLIBC_2.32' not found (required by ...)".
        let first = err
            .lines()
            .find_map(|l| l.split_once("version `").map(|(_, v)| v))
            .and_then(|v| v.split_once('\'').map(|(v, _)| v))
            .map_or_else(String::new, |v| format!(" (it needs {v})"));
        return format!(
            "The burrowd sent to {host} can't run there: its C library is older{first}.\n\n\
             Install a static build with `sudo pacman -S rust-musl musl` (or your system's \
             musl Rust target), then run scripts/install-desktop.sh again."
        );
    }
    let detail = if err.is_empty() { stdout.trim() } else { err };
    format!("burrowd on {host} failed: {detail}")
}

/// Sends `bin` to the host as `burrowd-<hash>`, via a temporary name, so a
/// broken transfer never leaves a runnable half.
fn upload(host: &str, bin: &Path, hash: &str) -> Result<(), String> {
    let bytes = std::fs::read(bin).map_err(|e| format!("Couldn't read {}: {e}", bin.display()))?;
    let script = format!(
        "set -e; D=\"$HOME/{BIN_DIR}\"; mkdir -p \"$D\"; \
         cat > \"$D/{BIN_PREFIX}{hash}.part\"; chmod 755 \"$D/{BIN_PREFIX}{hash}.part\"; \
         mv \"$D/{BIN_PREFIX}{hash}.part\" \"$D/{BIN_PREFIX}{hash}\""
    );
    let mut child = ssh(host, &[])
        .arg("sh")
        .arg("-c")
        .arg(shell_quote(&script))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Couldn't run ssh: {e}"))?;
    let mut stdin = child.stdin.take().expect("piped");
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let out = child
        .wait_with_output()
        .map_err(|e| format!("Couldn't upload burrowd: {e}"))?;
    let wrote = writer.join().unwrap_or(Ok(()));
    if !out.status.success() || wrote.is_err() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Couldn't upload burrowd to {host}: {}", err.trim()));
    }
    Ok(())
}

/// Where the tunnel goes on the host: the daemon's listen address, over
/// loopback when it listens on every interface.
fn remote_target(listen: &str) -> Result<String, String> {
    let addr: SocketAddr = listen
        .parse()
        .map_err(|_| format!("burrowd reported an odd address: {listen}"))?;
    let ip = if addr.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else if addr.is_ipv6() {
        format!("[{}]", addr.ip())
    } else {
        addr.ip().to_string()
    };
    Ok(format!("{ip}:{}", addr.port()))
}

/// `ssh -L 127.0.0.1:<port>:<target>`, on `port` when it's still free, else
/// a fresh one. Ready once the local port takes connections.
///
/// The remote side reads its stdin, a pipe from this process: when the
/// window goes, so does the tunnel (and with it its SSH connection).
fn tunnel(host: &str, target: &str, port: Option<u16>) -> Result<(Child, u16), String> {
    let port = match port.filter(|p| TcpListener::bind(("127.0.0.1", *p)).is_ok()) {
        Some(p) => p,
        None => free_port().map_err(|e| format!("No free local port: {e}"))?,
    };
    let forward = format!("127.0.0.1:{port}:{target}");
    let mut child = ssh(host, &["-o", "ExitOnForwardFailure=yes", "-L", &forward])
        .arg("cat >/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Couldn't run ssh: {e}"))?;
    let local: SocketAddr = ([127, 0, 0, 1], port).into();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            return Err(format!("The tunnel to {host} closed: {}", err.trim()));
        }
        if TcpStream::connect_timeout(&local, Duration::from_millis(200)).is_ok() {
            return Ok((child, port));
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("The tunnel to {host} didn't open in time."));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Waits for the tunnel to end and says why (`""`, or ": <ssh's words>").
fn tunnel_end(child: &mut Child) -> String {
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    let _ = child.wait();
    let err = err.trim();
    if err.is_empty() {
        String::new()
    } else {
        format!(": {err}")
    }
}

fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// `s` in single quotes for a POSIX shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The burrowd builds this app can send.
struct Build {
    /// Names the upload (`burrowd-<hash>`): a hash of the default build.
    hash: String,
    /// `<data dir>/remote-bin/burrowd-<arch>`: static builds per CPU,
    /// installed by scripts/install-desktop.sh.
    dir: Option<PathBuf>,
    /// The `burrowd` installed beside this app (dynamically linked: runs on
    /// hosts with the same CPU and a C library at least as new).
    sibling: Option<PathBuf>,
}

impl Build {
    fn local() -> Result<Build, String> {
        let dir = burrow_ui::uploads::data_dir().map(|d| d.join("remote-bin"));
        let sibling = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("burrowd")))
            .filter(|p| p.is_file())
            .or_else(|| which("burrowd"));
        let mut b = Build {
            hash: String::new(),
            dir,
            sibling,
        };
        // The hash of the build x86_64 hosts get stands for the set: the
        // install script builds them all together.
        let any = b
            .for_arch(std::env::consts::ARCH)
            .or_else(|_| b.for_arch("x86_64"))
            .or_else(|_| b.for_arch("aarch64"))?;
        b.hash = hash_file(&any)?;
        Ok(b)
    }

    /// The build for a host whose `uname -m` is `arch`.
    fn for_arch(&self, arch: &str) -> Result<PathBuf, String> {
        let arch = match arch {
            "arm64" => "aarch64",
            a => a,
        };
        if let Ok(p) = std::env::var("BURROW_REMOTE_BIN")
            && !p.is_empty()
        {
            return Ok(PathBuf::from(p));
        }
        if let Some(p) = self
            .dir
            .as_ref()
            .map(|d| d.join(format!("burrowd-{arch}")))
            .filter(|p| p.is_file())
        {
            return Ok(p);
        }
        if arch == std::env::consts::ARCH
            && let Some(p) = &self.sibling
        {
            return Ok(p.clone());
        }
        Err(format!(
            "There's no burrowd build for {arch} hosts. scripts/install-desktop.sh puts them in \
             {} (it needs your system's musl Rust target for that CPU, e.g. `rust-musl`).",
            self.dir
                .as_ref()
                .map_or("<data dir>/remote-bin".into(), |d| d.display().to_string())
        ))
    }
}

/// Tells builds apart, nothing more: FNV-1a over the length and 64 KiB
/// from every MiB of the file (a release build is tens of MB; reading it all
/// on every connect would be wasted work), as hex.
fn hash_file(p: &Path) -> Result<String, String> {
    use std::io::{Seek, SeekFrom};
    let err = |e: std::io::Error| format!("Couldn't read {}: {e}", p.display());
    let mut f = std::fs::File::open(p).map_err(err)?;
    let len = f.metadata().map_err(err)?.len();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    eat(&len.to_le_bytes());
    let mut buf = vec![0u8; 64 * 1024];
    let mut at = 0u64;
    while at < len {
        f.seek(SeekFrom::Start(at)).map_err(err)?;
        let n = f.read(&mut buf).map_err(err)?;
        eat(&buf[..n]);
        at += 1024 * 1024;
    }
    // The end too: a small change there would otherwise go unseen.
    if len > buf.len() as u64 {
        f.seek(SeekFrom::End(-(buf.len() as i64))).map_err(err)?;
        let n = f.read(&mut buf).map_err(err)?;
        eat(&buf[..n]);
    }
    Ok(format!("{h:016x}"))
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_for_sh() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn tunnels_to_loopback_for_wildcards() {
        assert_eq!(remote_target("0.0.0.0:7878").unwrap(), "127.0.0.1:7878");
        assert_eq!(remote_target("127.0.0.1:7979").unwrap(), "127.0.0.1:7979");
        assert_eq!(remote_target("[::1]:7878").unwrap(), "[::1]:7878");
        assert!(remote_target("nonsense").is_err());
    }

    #[test]
    fn explains_key_and_glibc_failures() {
        let e = explain_failure("box", Some(255), "Permission denied (publickey).", "");
        assert!(e.contains("key-based login") && e.contains("ssh box"));
        let e = explain_failure(
            "box",
            Some(1),
            "burrowd-x: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.39' not found",
            "",
        );
        assert!(e.contains("static build"));
    }
}
