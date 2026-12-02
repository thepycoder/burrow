//! Incremental reading of session files. Claude Code only appends to a
//! session's JSONL, so after the first read only the new bytes are parsed:
//! a long session being written every few seconds costs the size of each
//! append instead of the whole file (a 28 MB session took ~a core when it
//! was re-read on every write).
//!
//! A file that shrank, was replaced (another inode) or was rewritten without
//! growing (same size, new mtime) is read from the start. Only complete
//! lines are consumed; a half-written last line waits for the next read. A
//! few recently read files are kept; others start over.
//!
//! Files are read through a bounded buffer ([`read_lines`]), so reading a
//! large session never holds all of it in memory at once.

use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use super::transcript::{LineState, ParsedSession};

/// Files whose parse state is kept.
const KEEP: usize = 12;

/// Read buffer size. A line longer than this grows the buffer while it is
/// read (Claude Code writes single lines of over a megabyte).
pub(crate) const READ_CHUNK: usize = 512 * 1024;

/// What a file at a known path looked like: its inode, size and mtime, and
/// the device it was on. Every cache is keyed by path; a result cached for
/// the path stays valid while inode, size and mtime are unchanged
/// ([`Self::unchanged`]).
///
/// The device number is recorded but never compared. On btrfs subvolumes,
/// NFS, ZFS and other filesystems with anonymous device numbers it is handed
/// out at mount time, so it can differ after a reboot or a remount while
/// every file is the same, and summaries stored by an earlier run would all
/// miss. Leaving it out costs nothing in practice: another file at the same
/// path would also need the same inode, size and nanosecond mtime to be
/// taken for the cached one (a file deleted and recreated on the same
/// filesystem, the case that does happen, is the same device anyway). git
/// leaves st_dev out of its stat check for the same reason.
///
/// No `PartialEq`: comparing all four fields is never the right test.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileStamp {
    /// Not compared (see above); kept for [`CachedSummary`](super::CachedSummary).
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
}

impl FileStamp {
    #[cfg(unix)]
    pub fn of(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            mtime_ns: meta
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.mtime_nsec()),
        }
    }

    #[cfg(not(unix))]
    pub fn of(meta: &Metadata) -> Self {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i64);
        Self {
            dev: 0,
            ino: 0,
            size: meta.len(),
            mtime_ns,
        }
    }

    /// Whether the file at the path is still the one that looked like
    /// `self` (the same inode; the device is not compared).
    pub fn same_file(&self, now: &FileStamp) -> bool {
        self.ino == now.ino
    }

    /// Whether the file at the path is unchanged since it looked like
    /// `self`: same file, same size and same mtime.
    pub fn unchanged(&self, now: &FileStamp) -> bool {
        self.same_file(now) && self.size == now.size && self.mtime_ns == now.mtime_ns
    }

    /// Whether a file that was read up to `offset` when it looked like
    /// `self` can be read on from there now that it looks like `now`: same
    /// file, not shorter than what was read, and not rewritten in place
    /// (an append always changes the size).
    pub fn continues(&self, offset: u64, now: &FileStamp) -> bool {
        self.same_file(now)
            && now.size >= offset
            && !(now.size == self.size && now.mtime_ns != self.mtime_ns)
    }
}

/// Reads `file` from `from` up to `to` through `buf` and passes the complete
/// lines to `feed`, as text holding one or more whole lines. Returns the
/// offset just after the last complete line; the partial last line, if any,
/// is left in `buf`.
pub(crate) fn read_lines(
    file: &mut File,
    from: u64,
    to: u64,
    buf: &mut Vec<u8>,
    mut feed: impl FnMut(&str),
) -> io::Result<u64> {
    buf.clear();
    let mut offset = from;
    let mut left = to.saturating_sub(from);
    if left == 0 {
        return Ok(offset);
    }
    file.seek(SeekFrom::Start(from))?;
    buf.reserve((left as usize).min(READ_CHUNK));
    while left > 0 {
        if buf.len() == buf.capacity() {
            // The buffer holds part of one line: grow it for that line.
            buf.reserve(buf.len().min(left as usize));
        }
        let start = buf.len();
        let room = (buf.capacity() - start) as u64;
        let n = file.by_ref().take(room.min(left)).read_to_end(buf)?;
        if n == 0 {
            break; // the file shrank since it was measured
        }
        left -= n as u64;
        if let Some(i) = buf[start..].iter().rposition(|&b| b == b'\n') {
            let end = start + i + 1;
            feed_text(&buf[..end], &mut feed);
            offset += end as u64;
            buf.drain(..end);
        }
    }
    Ok(offset)
}

/// Passes whole lines to `feed` as text. A line that isn't valid UTF-8 is
/// converted on its own, replacing bad bytes as `String::from_utf8_lossy`
/// does; a newline never belongs to a multi-byte sequence, so this gives the
/// same text as converting everything at once.
fn feed_text(mut lines: &[u8], feed: &mut impl FnMut(&str)) {
    loop {
        match std::str::from_utf8(lines) {
            Ok(text) => {
                feed(text);
                return;
            }
            Err(e) => {
                let bad = e.valid_up_to();
                let start = lines[..bad]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(0, |i| i + 1);
                let end = lines[bad..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(lines.len(), |i| bad + i + 1);
                feed(std::str::from_utf8(&lines[..start]).expect("valid before the bad line"));
                feed(&String::from_utf8_lossy(&lines[start..end]));
                lines = &lines[end..];
            }
        }
    }
}

/// The partial last line [`read_lines`] left in its buffer, if it is text.
pub(crate) fn partial_line(buf: &[u8]) -> Option<&str> {
    std::str::from_utf8(buf).ok().filter(|s| !s.is_empty())
}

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
    /// The file as it was when read.
    stamp: FileStamp,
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

impl<S: LineFeed> IncrementalReader<S> {
    pub fn parse(&self, path: &Path) -> std::io::Result<ParsedSession> {
        let mut file = File::open(path)?;
        let stamp = FileStamp::of(&file.metadata()?);
        // Take the entry out so the lock isn't held while reading.
        let taken = self.entries.lock().unwrap().remove(path);
        let mut entry = match taken {
            Some(e) if e.stamp.continues(e.offset, &stamp) => e,
            _ => Entry {
                stamp,
                offset: 0,
                state: S::default(),
                used: Instant::now(),
            },
        };
        let mut buf = Vec::new();
        let state = &mut entry.state;
        entry.offset = read_lines(&mut file, entry.offset, stamp.size, &mut buf, |text| {
            state.feed(text)
        })?;
        entry.stamp = stamp;
        // A trailing line without its newline: parse it for this answer only
        // (the writer may still be appending it).
        let parsed = match partial_line(&buf) {
            Some(tail) => {
                let mut st = entry.state.clone();
                st.feed(tail);
                st.finish()
            }
            None => entry.state.finish(),
        };
        entry.used = Instant::now();
        let mut entries = self.entries.lock().unwrap();
        // Keep whichever of a concurrent reader's entries got further.
        match entries.get(path) {
            Some(other) if other.stamp.same_file(&stamp) && other.offset >= entry.offset => {}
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

    fn uuids(p: &ParsedSession) -> Vec<&str> {
        p.chain.iter().map(|r| r.uuid.as_str()).collect()
    }

    fn texts(p: &ParsedSession) -> Vec<&str> {
        p.chain.iter().map(|r| r.text.as_str()).collect()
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

    #[test]
    fn a_complete_last_line_without_newline_counts_for_this_answer_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(
            &path,
            format!("{}\n{}", rec("a", None, "one"), rec("b", Some("a"), "two")),
        )
        .unwrap();
        let r = IncrementalReader::<LineState>::default();
        assert_eq!(uuids(&r.parse(&path).unwrap()), ["a", "b"]);
        // Completing the line doesn't feed it twice.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f).unwrap();
        writeln!(f, "{}", rec("c", Some("b"), "three")).unwrap();
        assert_eq!(uuids(&r.parse(&path).unwrap()), ["a", "b", "c"]);
    }

    #[test]
    fn invalid_utf8_is_replaced_in_that_line_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(rec("a", None, "caf\u{e9}").as_bytes());
        bytes.push(b'\n');
        // "bad" followed by a lone continuation byte and a truncated
        // three-byte sequence.
        let bad = rec("b", Some("a"), "bad@#");
        let at = bad.find('@').unwrap();
        bytes.extend_from_slice(&bad.as_bytes()[..at]);
        bytes.extend_from_slice(&[0x80, 0xe2, 0x82]);
        bytes.extend_from_slice(&bad.as_bytes()[at + 2..]);
        bytes.push(b'\n');
        bytes.extend_from_slice(rec("c", Some("b"), "ok \u{20ac}").as_bytes());
        bytes.push(b'\n');
        std::fs::write(&path, &bytes).unwrap();
        let inc = IncrementalReader::<LineState>::default()
            .parse(&path)
            .unwrap();
        let full = ParsedSession::parse_str(&String::from_utf8_lossy(&bytes));
        assert_eq!(
            texts(&inc),
            ["caf\u{e9}", "bad\u{fffd}\u{fffd}", "ok \u{20ac}"]
        );
        assert_eq!(texts(&inc), texts(&full));
        // A partial last line that isn't valid UTF-8 is left for later.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(&rec("d", Some("c"), "x").as_bytes()[..30])
            .unwrap();
        f.write_all(&[0xff]).unwrap();
        assert_eq!(
            uuids(
                &IncrementalReader::<LineState>::default()
                    .parse(&path)
                    .unwrap()
            ),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn lines_longer_than_the_buffer_and_split_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        // Two lines well over the buffer size, each with multi-byte text,
        // and short ones around them.
        let lines = [
            rec("a", None, "short"),
            rec(
                "b",
                Some("a"),
                &"\u{e9}t\u{e9} \u{20ac}\u{1f600} ".repeat(READ_CHUNK / 8),
            ),
            rec("c", Some("b"), &"\u{20ac}".repeat(READ_CHUNK / 2)),
            rec("d", Some("c"), "end"),
        ];
        let all = lines.join("\n") + "\n";
        let full = ParsedSession::parse_str(&all);
        assert_eq!(uuids(&full), ["a", "b", "c", "d"]);
        // Whole file at once.
        std::fs::write(&path, &all).unwrap();
        let once = IncrementalReader::<LineState>::default()
            .parse(&path)
            .unwrap();
        assert_eq!(texts(&once), texts(&full));
        // Appended in pieces cut mid-line, including inside multi-byte
        // characters; every answer matches a full parse of what is there.
        let r = IncrementalReader::<LineState>::default();
        let mut f = std::fs::File::create(&path).unwrap();
        let bytes = all.as_bytes();
        let euro = all.find('\u{20ac}').unwrap();
        let cuts = [
            7,
            euro + 1,
            euro + 2,
            READ_CHUNK + 3,
            bytes.len() / 2,
            bytes.len() - 5,
            bytes.len(),
        ];
        let mut written = 0;
        for cut in cuts {
            f.write_all(&bytes[written..cut]).unwrap();
            f.flush().unwrap();
            written = cut;
            let inc = r.parse(&path).unwrap();
            let expect = ParsedSession::parse_str(
                std::str::from_utf8(&bytes[..cut])
                    .unwrap_or_else(|e| std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap()),
            );
            assert_eq!(texts(&inc), texts(&expect), "cut at {cut}");
        }
    }

    #[test]
    fn a_file_rewritten_with_the_same_size_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, format!("{}\n", rec("a", None, "one"))).unwrap();
        let r = IncrementalReader::<LineState>::default();
        assert_eq!(texts(&r.parse(&path).unwrap()), ["one"]);
        // Same inode and size, new content and mtime.
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        (&f).write_all(rec("a", None, "two").as_bytes()).unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(texts(&r.parse(&path).unwrap()), ["two"]);
    }

    #[test]
    fn stamps_compare_inode_size_and_mtime_but_not_the_device() {
        let was = FileStamp {
            dev: 0x2d,
            ino: 4711,
            size: 1000,
            mtime_ns: 1_764_496_800_123_456_789,
        };
        let now = |f: fn(&mut FileStamp)| {
            let mut s = was;
            f(&mut s);
            s
        };
        // A btrfs subvolume, NFS or ZFS mount can get another device
        // number after a reboot; the files are the same.
        let other_dev = now(|s| s.dev = 0x31);
        assert!(was.same_file(&other_dev));
        assert!(was.unchanged(&other_dev));
        assert!(was.continues(was.size, &other_dev));
        let grown = now(|s| {
            s.dev = 0x31;
            s.size += 10;
            s.mtime_ns += 1;
        });
        assert!(!was.unchanged(&grown));
        assert!(was.continues(was.size, &grown));
        // Any of inode, size and mtime differing is a change.
        assert!(was.unchanged(&was));
        for changed in [
            now(|s| s.ino += 1),
            now(|s| s.size += 1),
            now(|s| s.size -= 1),
            now(|s| s.mtime_ns += 1),
            now(|s| s.mtime_ns -= 1),
        ] {
            assert!(!was.unchanged(&changed), "{changed:?}");
        }
        assert!(!was.continues(was.size, &now(|s| s.ino += 1)));
        assert!(!was.continues(was.size, &now(|s| s.size -= 1)));
        assert!(!was.continues(was.size, &now(|s| s.mtime_ns += 1)));
    }
}
