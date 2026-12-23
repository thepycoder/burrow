//! Links clicked in messages. Web and mail links go to the browser and mail
//! app through rune (which refuses every other scheme); links to files
//! (`[conv.rs](crates/burrow-ui/src/ui/conv.rs#L42)`, `/abs/path.rs:12`,
//! `file:///…`) open in the code editor at their line (see `editor`),
//! resolved against the folder the agent works in.
// The web build has no files to open: most of this goes unused there.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

use std::path::{Path, PathBuf};

use burrow_protocol::file_link::{absolute, local_part, resolve, scheme, strip_line_suffix};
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
        } else if crate::editor::is_document(&path)
            || (crate::editor::is_web_page(&path) && line.or(at).is_none())
            || self.editors.found.is_empty()
        {
            if let Err(e) = (self.editors.run)(&crate::editor::default_app(text.clone())) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn web_links() {
        assert!(is_web("https://x.org") && is_web("MAILTO:a@b") && !is_web("src/a.rs"));
    }
}
