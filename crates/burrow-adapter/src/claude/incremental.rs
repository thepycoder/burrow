//! Incremental reading of session files. Claude Code only appends to a
//! session's JSONL, so after the first read only the new bytes are parsed:
//! a long session being written every few seconds costs the size of each
//! append instead of the whole file (a 28 MB session took ~a core when it
//! was re-read on every write).
//!
//! A file that shrank or was replaced (another inode) is read from the
//! start. Only complete lines are consumed; a half-written last line waits
//! for the next read. A few recently read files are kept; others start over.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use super::transcript::{LineState, ParsedSession};

/// Files whose parse state is kept.
const KEEP: usize = 12;

/// A parse of a session file's lines that can be fed lines as they are
/// appended and finished into a [`ParsedSession`] at any point: Claude
/// Code's JSONL ([`LineState`]) or Copilot's `events.jsonl`.
pub trait LineFeed: Default + Clone {
    fn feed(&mut self, chunk: &str);
    fn finish(&self) -> ParsedSession;
}

impl LineFeed for LineState {
    fn feed(&mut self, chunk: &str) {
        LineState::feed(self, chunk)
    }
    fn finish(&self) -> ParsedSession {
        LineState::finish(self)
    }
}

struct Entry<S> {
    file_id: u64,
    /// Bytes consumed (always just after a newline).
    offset: u64,
    state: S,
    used: Instant,
}

pub struct IncrementalReader<S = LineState> {
    entries: Mutex<HashMap<PathBuf, Entry<S>>>,
}

impl<S> Default for IncrementalReader<S> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> u64 {
    0
}

impl<S: LineFeed> IncrementalReader<S> {
    pub fn parse(&self, path: &Path) -> std::io::Result<ParsedSession> {
        let mut file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        let id = file_id(&meta);
        let len = meta.len();
        // Take the entry out so the lock isn't held while reading.
        let taken = self.entries.lock().unwrap().remove(path);
        let mut entry = match taken {
            Some(e) if e.file_id == id && e.offset <= len => e,
            _ => Entry {
                file_id: id,
                offset: 0,
                state: S::default(),
                used: Instant::now(),
            },
        };
        if len > entry.offset {
            file.seek(SeekFrom::Start(entry.offset))?;
            let mut buf = Vec::with_capacity((len - entry.offset) as usize);
            (&mut file).take(len - entry.offset).read_to_end(&mut buf)?;
            if let Some(end) = buf.iter().rposition(|b| *b == b'\n') {
                let complete = &buf[..=end];
                entry.state.feed(&String::from_utf8_lossy(complete));
                entry.offset += complete.len() as u64;
            }
        }
        // A trailing line without its newline: parse it for this answer only
        // (the writer may still be appending it).
        let parsed = if len > entry.offset {
            let mut st = entry.state.clone();
            file.seek(SeekFrom::Start(entry.offset))?;
            let mut tail = String::new();
            let _ = (&mut file)
                .take(len - entry.offset)
                .read_to_string(&mut tail);
            st.feed(&tail);
            st.finish()
        } else {
            entry.state.finish()
        };
        entry.used = Instant::now();
        let mut entries = self.entries.lock().unwrap();
        // Keep whichever of a concurrent reader's entries got further.
        match entries.get(path) {
            Some(other) if other.file_id == id && other.offset >= entry.offset => {}
            _ => {
                entries.insert(path.to_path_buf(), entry);
            }
        }
        while entries.len() > KEEP {
            let oldest = entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(p, _)| p.clone());
            match oldest {
                Some(p) => entries.remove(&p),
                None => break,
            };
        }
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn rec(uuid: &str, parent: Option<&str>, text: &str) -> String {
        let parent = parent.map(|p| format!("\"{p}\"")).unwrap_or("null".into());
        format!(
            r#"{{"type":"user","uuid":"{uuid}","parentUuid":{parent},"sessionId":"s","cwd":"/w","message":{{"role":"user","content":"{text}"}}}}"#
        )
    }

    #[test]
    fn appends_are_read_incrementally_and_match_a_full_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "{}", rec("a", None, "first prompt")).unwrap();
        let r = IncrementalReader::<LineState>::default();
        assert_eq!(r.parse(&path).unwrap().chain.len(), 1);
        // A half-written line is seen once complete, and not before.
        write!(f, "{}", &rec("b", Some("a"), "second")[..20]).unwrap();
        f.flush().unwrap();
        assert_eq!(r.parse(&path).unwrap().chain.len(), 1);
        writeln!(f, "{}", &rec("b", Some("a"), "second")[20..]).unwrap();
        writeln!(
            f,
            r#"{{"type":"custom-title","customTitle":"Renamed","sessionId":"s"}}"#
        )
        .unwrap();
        let inc = r.parse(&path).unwrap();
        let full = ParsedSession::parse_file(&path).unwrap();
        assert_eq!(inc.chain.len(), 2);
        assert_eq!(
            inc.chain.iter().map(|c| &c.uuid).collect::<Vec<_>>(),
            full.chain.iter().map(|c| &c.uuid).collect::<Vec<_>>()
        );
        assert_eq!(inc.title.as_deref(), Some("Renamed"));
        assert_eq!(inc.title, full.title);
        // A rewritten (shorter) file is read from the start.
        drop(f);
        std::fs::write(&path, format!("{}\n", rec("z", None, "fresh"))).unwrap();
        let again = r.parse(&path).unwrap();
        assert_eq!(again.chain.len(), 1);
        assert_eq!(again.chain[0].uuid, "z");
    }
}
