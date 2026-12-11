//! Links clicked in messages. Web and mail links go to the browser and mail
//! app through rune (which refuses every other scheme); links to files
//! (`[conv.rs](crates/burrow-ui/src/ui/conv.rs#L42)`, `/abs/path.rs:12`,
//! `file:///…`) open in the file's default app, resolved against the
//! session's folder.
// The web build has no files to open: most of this goes unused there.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

use std::path::{Path, PathBuf};

use rune::Tx;

use crate::State;

impl State {
    /// Opens a link clicked in `thread` (`None`: outside any thread, where
    /// relative paths can't be resolved).
    pub fn open_link(&mut self, thread: Option<&str>, url: &str, tx: &mut Tx) {
        let url = url.trim();
        if is_web(url) {
            if let Err(e) = tx.open_url(url) {
                self.error = Some(format!("Couldn't open {url}: {e}"));
            }
            return;
        }
        if url.starts_with('#') {
            return; // an anchor within the message: nothing to open
        }
        self.open_file_link(thread, url);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_file_link(&mut self, thread: Option<&str>, url: &str) {
        if let Some(r) = &self.remote {
            self.error = Some(format!(
                "{} is on {}, so it can't be opened from this window.",
                url, r.host
            ));
            return;
        }
        let cwd = thread
            .and_then(|t| self.model.thread(t))
            .map(|t| PathBuf::from(&t.cwd));
        let home = dirs::home_dir();
        // `a.rs:12` reads as a scheme too: a file that's there wins.
        let Some(path) = resolve(url, cwd.as_deref(), home.as_deref(), &|p| p.exists()) else {
            self.error = Some(match scheme(url) {
                Some(s) => format!("Burrow doesn't open {s}: links ({url})."),
                None => format!("Couldn't find {url}."),
            });
            return;
        };
        if let Err(e) = open_path(&path) {
            self.error = Some(format!("Couldn't open {}: {e}", path.display()));
        }
    }

    /// The web UI runs on another machine than the files.
    #[cfg(target_arch = "wasm32")]
    fn open_file_link(&mut self, _thread: Option<&str>, url: &str) {
        self.error = Some(format!(
            "{url} is on the machine burrowd runs on; open it there."
        ));
    }
}

fn is_web(url: &str) -> bool {
    matches!(
        scheme(url).map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("http" | "https" | "mailto")
    )
}

/// The link's scheme, if it has one other than `file`. A single letter is a
/// Windows drive (`C:\…`), not a scheme.
fn scheme(url: &str) -> Option<&str> {
    let (s, _) = url.split_once(':')?;
    let ok = s.len() > 1
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    (ok && !s.eq_ignore_ascii_case("file")).then_some(s)
}

/// The existing file a link points at: a `file:` URL, an absolute path,
/// `~/…`, or a path relative to `cwd`. A `#L12` fragment or `:12` / `:12:3`
/// / `:12-20` line suffix is dropped when the path with it doesn't exist.
fn resolve(
    url: &str,
    cwd: Option<&Path>,
    home: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let raw = match url.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("file://") => {
            let rest = &url[7..];
            // file://host/path: only this machine's files.
            match rest.find('/') {
                Some(0) => rest,
                Some(i) if rest[..i].eq_ignore_ascii_case("localhost") => &rest[i..],
                _ => return None,
            }
        }
        _ => url,
    };
    let raw = raw.split('#').next().unwrap_or(raw);
    let decoded = percent_decode(raw);
    let mut candidates = vec![decoded.clone()];
    if let Some(stripped) = strip_line_suffix(&decoded) {
        candidates.push(stripped.to_string());
    }
    candidates.into_iter().find_map(|c| {
        let p = absolute(&c, cwd, home)?;
        exists(&p).then_some(p)
    })
}

fn absolute(path: &str, cwd: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return Some(home?.join(rest));
    }
    let p = Path::new(path);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        Some(cwd?.join(p))
    }
}

/// `foo.rs:12`, `foo.rs:12:3`, `foo.rs:12-20` → `foo.rs`.
fn strip_line_suffix(path: &str) -> Option<&str> {
    let mut end = path.len();
    let mut stripped = false;
    while let Some(i) = path[..end].rfind(':') {
        let tail = &path[i + 1..end];
        let num = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let ok = match tail.split_once('-') {
            Some((a, b)) => num(a) && num(b),
            None => num(tail),
        };
        if !ok || i == 0 {
            break;
        }
        end = i;
        stripped = true;
    }
    stripped.then(|| &path[..end])
}

/// `%20` → ` `; anything malformed stays as written.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Hands the file to the desktop's default app for it, as a double-click in
/// the file manager would.
#[cfg(not(target_arch = "wasm32"))]
fn open_path(path: &Path) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else {
        Command::new("xdg-open")
    };
    let mut child = cmd
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Reaped off the UI thread: xdg-open can wait on the app it starts.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(url: &str, files: &[&str]) -> Option<String> {
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        resolve(
            url,
            Some(Path::new("/proj")),
            Some(Path::new("/home/me")),
            &|p| files.iter().any(|f| f == p),
        )
        .map(|p| p.display().to_string())
    }

    #[test]
    fn relative_paths_resolve_against_the_session_folder() {
        assert_eq!(
            res("src/a.rs", &["/proj/src/a.rs"]).as_deref(),
            Some("/proj/src/a.rs")
        );
        assert_eq!(
            res("./a.md", &["/proj/a.md"]).as_deref(),
            Some("/proj/./a.md")
        );
    }

    #[test]
    fn line_fragments_and_suffixes_are_dropped() {
        let f = &["/proj/src/a.rs"];
        for url in [
            "src/a.rs#L12",
            "src/a.rs:12",
            "src/a.rs:12:3",
            "src/a.rs:12-20",
            "src/a.rs#section",
        ] {
            assert_eq!(res(url, f).as_deref(), Some("/proj/src/a.rs"), "{url}");
        }
    }

    #[test]
    fn a_colon_that_is_part_of_the_name_stays() {
        assert_eq!(
            res("notes:12", &["/proj/notes:12"]).as_deref(),
            Some("/proj/notes:12")
        );
    }

    #[test]
    fn absolute_home_and_file_urls() {
        assert_eq!(
            res("/etc/x.conf", &["/etc/x.conf"]).as_deref(),
            Some("/etc/x.conf")
        );
        assert_eq!(
            res("~/n.txt", &["/home/me/n.txt"]).as_deref(),
            Some("/home/me/n.txt")
        );
        assert_eq!(
            res("file:///tmp/a%20b.pdf", &["/tmp/a b.pdf"]).as_deref(),
            Some("/tmp/a b.pdf")
        );
        assert_eq!(
            res("file://localhost/tmp/x", &["/tmp/x"]).as_deref(),
            Some("/tmp/x")
        );
        assert_eq!(res("file://other/tmp/x", &["/tmp/x"]), None);
    }

    #[test]
    fn missing_files_resolve_to_nothing() {
        assert_eq!(res("src/gone.rs:3", &[]), None);
    }

    #[test]
    fn a_bare_file_name_with_a_line() {
        assert_eq!(
            res("a.rs:12", &["/proj/a.rs"]).as_deref(),
            Some("/proj/a.rs")
        );
    }

    #[test]
    fn schemes() {
        assert!(is_web("https://x.org") && is_web("MAILTO:a@b") && !is_web("src/a.rs"));
        assert_eq!(scheme("vscode://x"), Some("vscode"));
        assert_eq!(scheme("file:///x"), None);
        assert_eq!(scheme("C:\\x"), None);
        assert_eq!(scheme("src/a.rs:12"), None);
        assert_eq!(scheme("a.rs:12"), Some("a.rs"));
    }
}
