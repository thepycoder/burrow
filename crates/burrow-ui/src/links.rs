//! Links clicked in messages. Web and mail links go to the browser and mail
//! app through rune (which refuses every other scheme); links to files
//! (`[conv.rs](crates/burrow-ui/src/ui/conv.rs#L42)`, `/abs/path.rs:12`,
//! `file:///…`) open in the code editor at their line (see `editor`),
//! resolved against the folder the agent works in.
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
        self.open_path(thread, url, None);
    }

    /// Opens a file as an agent or a link names it, at `line` or the line
    /// it ends in. In the code editor, or for pictures and documents their
    /// default app. Relative paths are looked for where `thread`'s agent
    /// works now, then in the folder it started in.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_path(&mut self, thread: Option<&str>, url: &str, line: Option<u32>) {
        let mut bases: Vec<PathBuf> = Vec::new();
        if let Some(t) = thread {
            bases.extend(self.workspace(t).map(|w| PathBuf::from(w.folder)));
            bases.extend(self.model.thread(t).map(|t| PathBuf::from(&t.cwd)));
        }
        if let Some(r) = &self.remote {
            // Its files can't be looked at from here: taken at its word.
            let host = r.host.clone();
            match far_path(url, bases.first().map(PathBuf::as_path)) {
                Some((path, at)) => self.open_file(thread, &path.to_string_lossy(), line.or(at)),
                None => {
                    self.error = Some(format!("Can't tell which file on {host} {url} is."));
                }
            }
            return;
        }
        let home = dirs::home_dir();
        // `a.rs:12` reads as a scheme too: a file that's there wins.
        let Some((path, at)) = resolve(url, &bases, home.as_deref(), &|p| p.exists()) else {
            self.error = Some(match scheme(url) {
                Some(s) => format!("Burrow doesn't open {s}: links ({url})."),
                None => format!("Couldn't find {url}."),
            });
            return;
        };
        let text = path.to_string_lossy().into_owned();
        if path.is_dir() {
            self.open_folder(thread.unwrap_or_default(), Some(text));
        } else if crate::editor::is_document(&path) || self.editors.found.is_empty() {
            if let Err(e) = (self.editors.run)(&default_app(text.clone())) {
                self.error = Some(format!("Couldn't open {text}: {e}"));
            }
        } else {
            self.open_file(thread, &text, line.or(at));
        }
    }

    /// The web UI runs on another machine than the files.
    #[cfg(target_arch = "wasm32")]
    fn open_file_link(&mut self, _thread: Option<&str>, url: &str) {
        self.error = Some(format!(
            "{url} is on the machine burrowd runs on; open it there."
        ));
    }

    #[cfg(target_arch = "wasm32")]
    pub fn open_path(&mut self, thread: Option<&str>, url: &str, _line: Option<u32>) {
        self.open_file_link(thread, url);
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

/// The existing file a link points at, and the line it names: a `file:`
/// URL, an absolute path, `~/…`, or a path relative to one of `bases` (the
/// first that has it). A `#L12` fragment or `:12` / `:12:3` / `:12-20`
/// suffix is the line when the path with it doesn't exist.
fn resolve(
    url: &str,
    bases: &[PathBuf],
    home: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<(PathBuf, Option<u32>)> {
    let (path, line) = local_part(url)?;
    let mut candidates = vec![(path.clone(), line)];
    if let Some((stripped, at)) = strip_line_suffix(&path) {
        candidates.push((stripped.to_string(), line.or(at)));
    }
    let roots: Vec<Option<&Path>> = if bases.is_empty() {
        vec![None]
    } else {
        bases.iter().map(|b| Some(b.as_path())).collect()
    };
    candidates.into_iter().find_map(|(c, line)| {
        roots.iter().find_map(|base| {
            let p = absolute(&c, *base, home)?;
            exists(&p).then_some((p, line))
        })
    })
}

/// [`resolve`] for a file on another machine, which can't be looked at: a
/// line suffix always is one, and `~` is nobody's here.
fn far_path(url: &str, base: Option<&Path>) -> Option<(PathBuf, Option<u32>)> {
    let (path, line) = local_part(url)?;
    let (path, at) = match strip_line_suffix(&path) {
        Some((p, at)) => (p.to_string(), at),
        None => (path, None),
    };
    if scheme(&path).is_some() {
        return None;
    }
    Some((absolute(&path, base, None)?, line.or(at)))
}

/// The path in a link (decoded) and the line its `#L12` fragment names.
fn local_part(url: &str) -> Option<(String, Option<u32>)> {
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
    let (path, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    let line = fragment.strip_prefix('L').and_then(|l| {
        let digits = l.find(|c: char| !c.is_ascii_digit()).unwrap_or(l.len());
        l[..digits].parse().ok()
    });
    Some((percent_decode(path), line))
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

/// `foo.rs:12`, `foo.rs:12:3`, `foo.rs:12-20` → `foo.rs` and 12.
fn strip_line_suffix(path: &str) -> Option<(&str, Option<u32>)> {
    let mut end = path.len();
    let mut line = None;
    while let Some(i) = path[..end].rfind(':') {
        let tail = &path[i + 1..end];
        let num = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let first = match tail.split_once('-') {
            Some((a, b)) if num(a) && num(b) => a,
            None if num(tail) => tail,
            _ => break,
        };
        if i == 0 {
            break;
        }
        end = i;
        line = Some(first.parse().ok());
    }
    line.map(|l| (&path[..end], l))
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
fn default_app(path: String) -> crate::editor::Launch {
    let opener: &[&str] = if cfg!(target_os = "macos") {
        &["open"]
    } else if cfg!(windows) {
        &["cmd", "/C", "start", ""]
    } else {
        &["xdg-open"]
    };
    let mut argv: Vec<String> = opener.iter().map(|s| s.to_string()).collect();
    argv.push(path);
    crate::editor::Launch { argv, dir: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(url: &str, files: &[&str]) -> Option<String> {
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        resolve(
            url,
            &[PathBuf::from("/proj/wt"), PathBuf::from("/proj")],
            Some(Path::new("/home/me")),
            &|p| files.iter().any(|f| f == p),
        )
        .map(|(p, line)| match line {
            Some(n) => format!("{} at {n}", p.display()),
            None => p.display().to_string(),
        })
    }

    #[test]
    fn the_agents_folder_comes_before_the_sessions() {
        let both = &["/proj/a.rs", "/proj/wt/a.rs"];
        assert_eq!(res("a.rs", both).as_deref(), Some("/proj/wt/a.rs"));
    }

    #[test]
    fn files_on_another_machine() {
        let far =
            |u: &str| far_path(u, Some(Path::new("/w"))).map(|(p, l)| (p.display().to_string(), l));
        assert_eq!(far("src/a.rs:12"), Some(("/w/src/a.rs".into(), Some(12))));
        assert_eq!(far("/b.rs#L3"), Some(("/b.rs".into(), Some(3))));
        assert_eq!(far("~/b.rs"), None);
        assert_eq!(far("ftp://x/y"), None);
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
    fn line_fragments_and_suffixes() {
        let f = &["/proj/src/a.rs"];
        for url in [
            "src/a.rs#L12",
            "src/a.rs#L12-L20",
            "src/a.rs:12",
            "src/a.rs:12:3",
            "src/a.rs:12-20",
        ] {
            let want = Some("/proj/src/a.rs at 12");
            assert_eq!(res(url, f).as_deref(), want, "{url}");
        }
        assert_eq!(
            res("src/a.rs#section", f).as_deref(),
            Some("/proj/src/a.rs")
        );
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
            Some("/proj/a.rs at 12")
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
