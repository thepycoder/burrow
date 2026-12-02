//! Session list summaries, without a full transcript parse.
//!
//! The session list needs a session's cwd, title, last activity and prompt
//! count. [`LineState`](super::transcript::LineState) builds every record
//! of the transcript to get them. Here each line is read through
//! [`Head`], which skips what a summary doesn't need, and only one small
//! node per uuid is kept: its parent, how many turns start at that uuid and
//! the first real prompt among them. The prompt count and title then come
//! from walking the uuids back from the newest record, the walk the full
//! parse makes for its active chain, so both give the same answers (the
//! tests compare them). The full parse's chain also has tool results and
//! the other blocks of its API messages; none of those starts a turn.
//!
//! Each summary is cached with its file's [`FileStamp`]. The parse state of
//! the few most recently modified files is kept, so a session that is being
//! written costs only its new lines per scan; other files are summarized
//! from the start when they change. [`CachedSummary`] lets the daemon keep
//! summaries across restarts.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use super::incremental::{FileStamp, partial_line, read_lines};
use super::record::{Head, UserContent};
use super::transcript::{RecKind, classify_user_text, parse_ts_str, prompt_title};
use super::uuids::{NONE, Uuids};
use crate::SessionSummary;

/// Files whose parse state is kept between scans.
const KEEP_STATES: usize = 8;
/// Threads for summarizing many files at once (a cold start).
const MAX_THREADS: usize = 4;
/// With less than this to read, a scan doesn't start threads.
const PARALLEL_MIN_BYTES: u64 = 1 << 20;

/// The version of what a [`SessionSummary`] holds and how it is derived
/// from a session file. Bump it when either changes (another title rule, a
/// new field), so a daemon drops the [`CachedSummary`] values it stored
/// with an older version instead of seeding them: a seeded summary is
/// trusted for as long as its file is unchanged.
pub const SUMMARY_FORMAT: u32 = 1;

/// A session summary with the state of the file it was made from, for a
/// daemon to store and hand back to
/// [`ClaudeAdapter::seed_summaries`](super::ClaudeAdapter::seed_summaries)
/// after a restart, so unchanged sessions aren't read again.
///
/// An entry is used while the file at `path` has the same inode, size and
/// mtime, so a file replaced by another of the same size and mtime is not
/// mistaken for it. `dev` is stored but not compared: on btrfs subvolumes,
/// NFS and ZFS the device number can change across a reboot while the
/// files stay the same.
#[derive(Debug, Clone, PartialEq)]
pub struct CachedSummary {
    /// The session file; also `summary.path`.
    pub path: PathBuf,
    /// The device the file was on, for information only (never compared).
    pub dev: u64,
    pub ino: u64,
    /// File size in bytes.
    pub size: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    pub summary: SessionSummary,
}

/// What changed in the summary cache since the last
/// [`ClaudeAdapter::take_summary_changes`](super::ClaudeAdapter::take_summary_changes),
/// each list sorted by path.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SummaryChanges {
    /// Sessions summarized again (new, or their file changed).
    pub changed: Vec<CachedSummary>,
    /// Session files that disappeared.
    pub removed: Vec<PathBuf>,
}

/// One uuid of a session.
#[derive(Debug, Clone, Copy)]
struct Node {
    /// The parent of the last record with this uuid (`NONE` for a root, or
    /// for a uuid only seen as a parent).
    parent: u32,
    /// Records with this uuid that start a turn (prompts, slash commands).
    turns: u32,
    /// The first real prompt with this uuid, as an index into `titles`.
    first_prompt: u32,
    /// The last chain walk that passed here.
    walk: u32,
}

const NEW_NODE: Node = Node {
    parent: NONE,
    turns: 0,
    first_prompt: NONE,
    walk: 0,
};

/// What a summary needs from the lines of one session file read so far.
#[derive(Debug, Clone, Default)]
struct LightState {
    uuids: Uuids,
    nodes: Vec<Node>,
    /// Titles made from each uuid's first real prompt, in file order, so the
    /// smallest index on the chain is the session's first prompt.
    titles: Vec<String>,
    custom_title: Option<String>,
    cwd: Option<String>,
    updated_at: i64,
    /// The newest record's uuid: the active chain is its ancestors.
    leaf: Option<u32>,
    /// The leaf of the last chain walk (if any), the walk's number, and
    /// what it found: turns on the chain and the first prompt's title.
    walked: Option<u32>,
    walk: u32,
    turns: u32,
    first_prompt: u32,
    /// A record was added for a uuid on the walked chain, which may change
    /// the chain or its counts: walk it again from the start.
    chain_touched: bool,
}

impl LightState {
    /// Parses whole lines, as [`LineState::feed`](super::transcript::LineState::feed) does.
    fn feed(&mut self, text: &str) {
        for line in text.lines() {
            self.feed_line(line);
        }
    }

    fn feed_line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let Some(head) = Head::parse(line) else {
            return; // torn last line of a session being written
        };
        if let Some(ts) = head.timestamp.as_deref().and_then(parse_ts_str) {
            self.updated_at = self.updated_at.max(ts);
        }
        let rtype = head.rtype.as_deref().unwrap_or("");
        if rtype == "custom-title" {
            if let Some(t) = head.custom_title {
                self.custom_title = Some(t.into_owned());
            }
            return;
        }
        let Some(uuid) = head.uuid else {
            return;
        };
        if head.is_sidechain == Some(true) {
            return;
        }
        if self.cwd.is_none() {
            self.cwd = head.cwd.map(Cow::into_owned);
        }
        let parent = match head.parent_uuid.or(head.logical_parent_uuid) {
            Some(p) => self.node(&p),
            None => NONE,
        };
        let node = self.node(&uuid);
        let is_prompt =
            rtype == "user" && head.is_compact_summary != Some(true) && head.is_meta != Some(true);
        let (kind, text) = match head.content {
            Some(UserContent::Text(t)) if is_prompt => classify_user_text(&t, 0),
            Some(UserContent::Blocks(b)) if is_prompt && !b.tool_result => b.classify(),
            _ => (RecKind::Hidden, String::new()),
        };
        let n = &mut self.nodes[node as usize];
        self.chain_touched |= n.walk == self.walk;
        n.parent = parent;
        match kind {
            RecKind::UserPrompt => {
                n.turns += 1;
                if n.first_prompt == NONE {
                    n.first_prompt = self.titles.len() as u32;
                    self.titles.push(prompt_title(&text));
                }
            }
            RecKind::CommandPrompt => n.turns += 1,
            _ => {}
        }
        self.leaf = Some(node);
    }

    fn node(&mut self, uuid: &str) -> u32 {
        let n = self.uuids.intern(uuid);
        if n as usize == self.nodes.len() {
            self.nodes.push(NEW_NODE);
        }
        n
    }

    /// Brings the active chain's turn count and first prompt up to date.
    fn update_chain(&mut self) {
        let Some(leaf) = self.leaf else {
            return;
        };
        if self.chain_touched || !self.extend_chain(leaf) {
            self.walk_chain(leaf);
        }
    }

    /// Walks from `leaf` back to the previously walked leaf, adding what it
    /// passes: records appended to the conversation cost only themselves.
    /// False if the walk doesn't end there (a branch, a rewind).
    fn extend_chain(&mut self, leaf: u32) -> bool {
        let Some(old) = self.walked else {
            return false;
        };
        let (mut turns, mut first) = (0, NONE);
        let mut cur = leaf;
        while cur != NONE {
            let n = &mut self.nodes[cur as usize];
            if n.walk == self.walk {
                if cur != old {
                    return false;
                }
                self.turns += turns;
                self.first_prompt = self.first_prompt.min(first);
                self.walked = Some(leaf);
                return true;
            }
            n.walk = self.walk;
            turns += n.turns;
            first = first.min(n.first_prompt);
            cur = n.parent;
        }
        false
    }

    fn walk_chain(&mut self, leaf: u32) {
        self.walk += 1;
        let (mut turns, mut first) = (0, NONE);
        let mut cur = leaf;
        // A uuid seen twice ends the walk (cycle guard).
        while cur != NONE && self.nodes[cur as usize].walk != self.walk {
            let n = &mut self.nodes[cur as usize];
            n.walk = self.walk;
            turns += n.turns;
            first = first.min(n.first_prompt);
            cur = n.parent;
        }
        self.turns = turns;
        self.first_prompt = first;
        self.walked = Some(leaf);
        self.chain_touched = false;
    }

    fn summary(&mut self, path: &Path, mtime: SystemTime) -> Option<SessionSummary> {
        self.update_chain();
        let walked = self.walked.is_some();
        let first_prompt = walked
            .then(|| self.titles.get(self.first_prompt as usize))
            .flatten();
        Some(SessionSummary {
            session_id: path.file_stem()?.to_string_lossy().into_owned(),
            cwd: self.cwd.clone().unwrap_or_default(),
            title: self
                .custom_title
                .clone()
                .or_else(|| first_prompt.cloned())
                .unwrap_or_else(|| "Untitled".into()),
            updated_at: if self.updated_at > 0 {
                self.updated_at
            } else {
                mtime
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0)
            },
            message_count: if walked { self.turns } else { 0 },
            path: path.to_path_buf(),
        })
    }
}

/// A file's parse state, kept to read on from `offset` when it grows.
struct Kept {
    stamp: FileStamp,
    offset: u64,
    state: LightState,
}

/// Summarizes `path`, reading on from `kept` if the file only grew since.
/// `None` if the file can't be read.
fn summarize_file(
    path: &Path,
    kept: Option<Kept>,
    buf: &mut Vec<u8>,
) -> Option<(SessionSummary, Kept)> {
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let stamp = FileStamp::of(&meta);
    let mtime = meta.modified().ok()?;
    let (mut state, from) = match kept {
        Some(k) if k.stamp.continues(k.offset, &stamp) => (k.state, k.offset),
        _ => (LightState::default(), 0),
    };
    let offset = read_lines(&mut file, from, stamp.size, buf, |text| state.feed(text)).ok()?;
    // A trailing line without its newline counts for this summary only
    // (the writer may still be appending it).
    let summary = match partial_line(buf) {
        Some(tail) => {
            let mut st = state.clone();
            st.feed(tail);
            st.summary(path, mtime)?
        }
        None => state.summary(path, mtime)?,
    };
    Some((
        summary,
        Kept {
            stamp,
            offset,
            state,
        },
    ))
}

struct Job {
    /// Position in the scanned file list.
    index: usize,
    path: PathBuf,
    kept: Option<Kept>,
    /// Bytes to read.
    bytes: u64,
}

/// The summary cache of [`ClaudeAdapter`](super::ClaudeAdapter).
#[derive(Default)]
pub(crate) struct Summaries {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    cached: HashMap<PathBuf, (FileStamp, SessionSummary)>,
    kept: Vec<(PathBuf, Kept)>,
    /// Changes are recorded from the first [`Summaries::seed`] or
    /// [`Summaries::take_changes`] on: until then nothing would drain them.
    tracking: bool,
    /// Since the last [`Summaries::take_changes`].
    changed: HashSet<PathBuf>,
    removed: HashSet<PathBuf>,
}

impl Inner {
    /// Starts recording changes. Every summary made so far counts as
    /// changed: the caller has seen none of them.
    fn track(&mut self) {
        if !self.tracking {
            self.tracking = true;
            self.changed.extend(self.cached.keys().cloned());
        }
    }

    fn take_kept(&mut self, path: &Path) -> Option<Kept> {
        let i = self.kept.iter().position(|(p, _)| p == path)?;
        Some(self.kept.swap_remove(i).1)
    }

    /// Keeps the parse states of the most recently modified files: the
    /// sessions being written.
    fn keep(&mut self, path: PathBuf, kept: Kept) {
        // A concurrent scan of the same file may have put one back.
        self.kept.retain(|(p, _)| *p != path);
        if self.kept.len() >= KEEP_STATES {
            let Some((oldest, _)) = self
                .kept
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, k))| k.stamp.mtime_ns)
            else {
                return;
            };
            if self.kept[oldest].1.stamp.mtime_ns >= kept.stamp.mtime_ns {
                return;
            }
            self.kept.swap_remove(oldest);
        }
        self.kept.push((path, kept));
    }
}

impl Summaries {
    /// Summaries of `files`, in that order, leaving out files that can't be
    /// read. Files whose cached summary is out of date are summarized, on
    /// several threads when there is a lot to read. Cached files that are
    /// not in `files` are forgotten.
    pub fn scan(&self, files: &[PathBuf]) -> Vec<SessionSummary> {
        let stamps: Vec<Option<FileStamp>> = files
            .iter()
            .map(|p| std::fs::metadata(p).ok().map(|m| FileStamp::of(&m)))
            .collect();
        let mut out: Vec<Option<SessionSummary>> = vec![None; files.len()];
        let mut jobs = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap();
            let present: HashSet<&Path> = files
                .iter()
                .zip(&stamps)
                .filter(|(_, s)| s.is_some())
                .map(|(p, _)| p.as_path())
                .collect();
            let gone: Vec<PathBuf> = inner
                .cached
                .keys()
                .filter(|p| !present.contains(p.as_path()))
                .cloned()
                .collect();
            for p in gone {
                inner.cached.remove(&p);
                inner.changed.remove(&p);
                inner.kept.retain(|(k, _)| *k != p);
                if inner.tracking {
                    inner.removed.insert(p);
                }
            }
            for (index, (path, stamp)) in files.iter().zip(&stamps).enumerate() {
                let Some(stamp) = stamp else {
                    continue;
                };
                // Seeded and scanned entries are matched alike, by
                // `FileStamp::unchanged` (the device is not compared).
                match inner.cached.get(path) {
                    Some((s, sum)) if s.unchanged(stamp) => out[index] = Some(sum.clone()),
                    _ => {
                        let kept = inner.take_kept(path);
                        let from = kept
                            .as_ref()
                            .filter(|k| k.stamp.continues(k.offset, stamp))
                            .map_or(0, |k| k.offset);
                        jobs.push(Job {
                            index,
                            path: path.clone(),
                            kept,
                            bytes: stamp.size.saturating_sub(from),
                        });
                    }
                }
            }
        }
        for (index, summary) in self.summarize(jobs) {
            out[index] = Some(summary);
        }
        out.into_iter().flatten().collect()
    }

    fn summarize(&self, mut jobs: Vec<Job>) -> Vec<(usize, SessionSummary)> {
        let bytes: u64 = jobs.iter().map(|j| j.bytes).sum();
        let threads = if bytes < PARALLEL_MIN_BYTES {
            1
        } else {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(MAX_THREADS)
                .min(jobs.len())
        };
        if threads < 2 {
            let mut buf = Vec::new();
            return jobs
                .into_iter()
                .filter_map(|j| self.summarize_job(j, &mut buf))
                .collect();
        }
        // Largest first, so no thread is left alone with a big file at the
        // end. Each thread reuses one read buffer and hands its results to
        // the cache as it goes, so memory stays bounded.
        jobs.sort_by_key(|j| Reverse(j.bytes));
        let queue = Mutex::new(jobs.into_iter());
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    s.spawn(|| {
                        let mut buf = Vec::new();
                        let mut done = Vec::new();
                        loop {
                            let Some(job) = queue.lock().unwrap().next() else {
                                break;
                            };
                            done.extend(self.summarize_job(job, &mut buf));
                        }
                        done
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect()
        })
    }

    fn summarize_job(&self, job: Job, buf: &mut Vec<u8>) -> Option<(usize, SessionSummary)> {
        let (summary, kept) = summarize_file(&job.path, job.kept, buf)?;
        let mut inner = self.inner.lock().unwrap();
        inner
            .cached
            .insert(job.path.clone(), (kept.stamp, summary.clone()));
        if inner.tracking {
            inner.removed.remove(&job.path);
            inner.changed.insert(job.path.clone());
        }
        inner.keep(job.path, kept);
        Some((job.index, summary))
    }

    pub fn seed(&self, cached: impl IntoIterator<Item = CachedSummary>) {
        let mut inner = self.inner.lock().unwrap();
        inner.track();
        for c in cached {
            let stamp = FileStamp {
                dev: c.dev,
                ino: c.ino,
                size: c.size,
                mtime_ns: c.mtime_ns,
            };
            let mut summary = c.summary;
            summary.path = c.path.clone();
            inner.cached.insert(c.path, (stamp, summary));
        }
    }

    pub fn take_changes(&self) -> SummaryChanges {
        let mut inner = self.inner.lock().unwrap();
        inner.track();
        let mut changed: Vec<CachedSummary> = std::mem::take(&mut inner.changed)
            .into_iter()
            .filter_map(|path| {
                let (stamp, summary) = inner.cached.get(&path)?.clone();
                Some(CachedSummary {
                    path,
                    dev: stamp.dev,
                    ino: stamp.ino,
                    size: stamp.size,
                    mtime_ns: stamp.mtime_ns,
                    summary,
                })
            })
            .collect();
        changed.sort_by(|a, b| a.path.cmp(&b.path));
        let mut removed: Vec<PathBuf> = std::mem::take(&mut inner.removed).into_iter().collect();
        removed.sort();
        SummaryChanges { changed, removed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::incremental::IncrementalReader;
    use crate::claude::{ClaudeAdapter, ClaudeConfig};
    use serde_json::{Value, json};
    use std::io::Write;

    /// What `scan_sessions` returned for a file before it had its own
    /// summarizer: a full parse.
    fn full_summary(path: &Path) -> SessionSummary {
        let parsed = IncrementalReader::<super::super::transcript::LineState>::default()
            .parse(path)
            .unwrap();
        let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
        SessionSummary {
            session_id: path.file_stem().unwrap().to_string_lossy().into_owned(),
            cwd: parsed.cwd.clone().unwrap_or_default(),
            title: parsed.title.clone().unwrap_or_else(|| "Untitled".into()),
            updated_at: if parsed.updated_at > 0 {
                parsed.updated_at
            } else {
                mtime
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0)
            },
            message_count: parsed.chain.iter().filter(|r| r.is_turn_boundary()).count() as u32,
            path: path.to_path_buf(),
        }
    }

    fn light_summary(path: &Path) -> SessionSummary {
        summarize_file(path, None, &mut Vec::new()).unwrap().0
    }

    fn rec(rtype: &str, uuid: &str, parent: Option<&str>, extra: Value) -> String {
        let mut v = json!({
            "parentUuid": parent,
            "isSidechain": false,
            "cwd": "/work/proj",
            "sessionId": "s",
            "type": rtype,
            "uuid": uuid,
            "timestamp": "2026-11-30T10:00:00.000Z",
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v.to_string()
    }

    fn prompt(uuid: &str, parent: Option<&str>, content: Value) -> String {
        rec(
            "user",
            uuid,
            parent,
            json!({"message": {"role": "user", "content": content}}),
        )
    }

    fn reply(uuid: &str, parent: &str, api: &str, text: &str) -> String {
        let content = json!([{"type": "text", "text": text}]);
        rec(
            "assistant",
            uuid,
            Some(parent),
            json!({"message": {"id": api, "content": content}}),
        )
    }

    fn tool_use(uuid: &str, parent: &str, api: &str, id: &str) -> String {
        let content =
            json!([{"type": "tool_use", "id": id, "name": "Bash", "input": {"command": "ls"}}]);
        rec(
            "assistant",
            uuid,
            Some(parent),
            json!({"message": {"id": api, "content": content}}),
        )
    }

    fn tool_result(uuid: &str, parent: &str, id: &str) -> String {
        let content = json!([{"type": "tool_result", "tool_use_id": id, "content": "ok"}]);
        prompt(uuid, Some(parent), content)
    }

    fn at(line: String, timestamp: Value) -> String {
        let mut v: Value = serde_json::from_str(&line).unwrap();
        v["timestamp"] = timestamp;
        v.to_string()
    }

    fn lines(ls: &[String]) -> Vec<u8> {
        (ls.join("\n") + "\n").into_bytes()
    }

    /// Synthetic sessions covering what a summary depends on.
    fn cases() -> Vec<(&'static str, Vec<u8>)> {
        let slash = "<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args></command-args>";
        let mut cases = vec![
            ("empty", Vec::new()),
            (
                "custom title, last one wins",
                lines(&[
                    prompt("u1", None, json!("Hello there")),
                    json!({"type": "custom-title", "customTitle": "First", "sessionId": "s"})
                        .to_string(),
                    reply("a1", "u1", "m1", "Hi"),
                    json!({"type": "custom-title", "customTitle": "Second"}).to_string(),
                    json!({"type": "custom-title", "customTitle": 7}).to_string(),
                ]),
            ),
            (
                "compaction bridged by logicalParentUuid",
                lines(&[
                    prompt("u1", None, json!("Old   question\n spanning lines")),
                    reply("a1", "u1", "m1", "Old answer"),
                    rec(
                        "system",
                        "cb",
                        None,
                        json!({"subtype": "compact_boundary", "logicalParentUuid": "a1"}),
                    ),
                    rec(
                        "user",
                        "cs",
                        Some("cb"),
                        json!({"isCompactSummary": true, "message": {"content": "Summary"}}),
                    ),
                    prompt("u2", Some("cs"), json!("New question")),
                    reply("a2", "u2", "m2", "New answer"),
                ]),
            ),
            (
                "sidechains are not the session",
                lines(&[
                    rec(
                        "user",
                        "s0",
                        None,
                        json!({"isSidechain": true, "cwd": "/side", "message": {"content": "Side"}}),
                    ),
                    prompt("u1", None, json!("Main prompt")),
                    rec(
                        "assistant",
                        "s1",
                        Some("u1"),
                        json!({"isSidechain": true, "message": {"id": "ms", "content": []}}),
                    ),
                    reply("a1", "u1", "m1", "Main answer"),
                    rec(
                        "user",
                        "s2",
                        Some("s1"),
                        json!({"isSidechain": true, "message": {"content": "Side again"}}),
                    ),
                ]),
            ),
            (
                "meta records and attachment-only prompts",
                lines(&[
                    rec(
                        "user",
                        "m0",
                        None,
                        json!({"isMeta": true, "message": {"content": "Caveat: meta"}}),
                    ),
                    prompt("u1", Some("m0"), json!([{"type": "image", "source": {}}])),
                    reply("a1", "u1", "m1", "Nice picture"),
                    prompt(
                        "u2",
                        Some("a1"),
                        json!([{"type": "image"}, {"type": "document"}, {"type": "text", "text": " "}]),
                    ),
                ]),
            ),
            (
                "interrupted prompts and slash commands",
                lines(&[
                    prompt("c1", None, json!(slash)),
                    prompt(
                        "u1",
                        Some("c1"),
                        json!("<system-reminder>hidden</system-reminder>"),
                    ),
                    prompt("u2", Some("u1"), json!("[Request interrupted by user]")),
                    prompt(
                        "u3",
                        Some("u2"),
                        json!([{"type": "text", "text": "[Request interrupted by user for tool use]"}]),
                    ),
                    prompt(
                        "u4",
                        Some("u3"),
                        json!([{"type": "text", "text": "Real"}, {"type": "text", "text": "prompt"}]),
                    ),
                    prompt("c2", Some("u4"), json!(slash)),
                ]),
            ),
            (
                "timestamps with offsets, without fractions, and broken",
                lines(&[
                    at(
                        prompt("u1", None, json!("one")),
                        json!("2026-11-30T10:00:00+02:00"),
                    ),
                    at(
                        reply("a1", "u1", "m1", "x"),
                        json!("2026-11-30T09:30:00.123456-01:00"),
                    ),
                    at(reply("a2", "a1", "m1", "y"), json!("2026-11-30 10:00:00Z")),
                    at(reply("a3", "a2", "m1", "z"), json!(1764496800000u64)),
                    at(reply("a4", "a3", "m1", "w"), json!("not a time")),
                    json!({"type": "api-request", "timestamp": "2026-12-01T00:00:00Z"}).to_string(),
                ]),
            ),
            (
                "no timestamps at all",
                lines(&[at(prompt("u1", None, json!("one")), Value::Null)]),
            ),
            (
                "rewind: the newest prompt branches from an older record",
                lines(&[
                    prompt("u1", None, json!("Start")),
                    reply("a1", "u1", "m1", "ok"),
                    prompt("u2", Some("a1"), json!("Abandoned")),
                    reply("a2", "u2", "m2", "ok"),
                    prompt("u3", Some("a1"), json!("Second try")),
                    rec(
                        "attachment",
                        "x1",
                        Some("u3"),
                        json!({"attachment": {"type": "hook"}}),
                    ),
                ]),
            ),
            (
                "parallel tool calls",
                lines(&[
                    prompt("u1", None, json!("Run things")),
                    tool_use("t1", "u1", "m1", "c1"),
                    tool_use("t2", "t1", "m1", "c2"),
                    tool_use("t3", "t2", "m1", "c3"),
                    tool_result("r1", "t1", "c1"),
                    tool_result("r2", "t2", "c2"),
                    json!({"type": "last-prompt", "lastPrompt": "x"}).to_string(),
                    tool_result("r3", "t3", "c3"),
                    rec(
                        "attachment",
                        "x1",
                        Some("r3"),
                        json!({"attachment": {"type": "hook"}}),
                    ),
                    reply("a1", "x1", "m2", "Done"),
                    prompt("u2", Some("a1"), json!("Next")),
                ]),
            ),
            (
                "duplicate uuids and a cycle",
                lines(&[
                    prompt("u1", None, json!("First")),
                    reply("a1", "u1", "m1", "ok"),
                    prompt("u2", Some("a1"), json!("Second")),
                    prompt("u2", Some("a1"), json!("Second again")),
                    prompt("u3", Some("u4"), json!("Loop a")),
                    prompt("u4", Some("u3"), json!("Loop b")),
                    prompt("u1", Some("u2"), json!("First, rewritten")),
                ]),
            ),
            (
                "fields of the wrong type and duplicate keys",
                lines(&[
                    r#"{"type":"user","uuid":"u1","parentUuid":null,"cwd":5,"message":{"content":"Prompt"},"timestamp":"2026-11-30T10:00:00Z"}"#.into(),
                    r#"{"type":"user","uuid":"u2","parentUuid":7,"logicalParentUuid":"u1","cwd":"/late","message":{"content":"Two"}}"#.into(),
                    r#"{"type":"user","uuid":"u3","parentUuid":"u2","isSidechain":"true","isMeta":1,"message":{"content":"Three"}}"#.into(),
                    r#"{"type":"assistant","uuid":"u4","parentUuid":"u3","message":{"content":"x"},"type":"user","message":{"content":"Four"}}"#.into(),
                    r#"{"type":"user","uuid":{"x":1},"parentUuid":"u4","message":{"content":"Not a record"}}"#.into(),
                    r#"["type","user"]"#.into(),
                    r#"{"type":"user","uuid":"u5","parentUuid":"u4","message":"plain string"}"#.into(),
                    r#"{"type":"user","uuid":"u6","parentUuid":"u5","message":{"content":[{"type":"text","text":5},"text",{"type":"text","text":"Six"}]}}"#.into(),
                    r#"{"type":"user","uuid":"u7","parentUuid":"u6","message":{"content":{"text":"Seven"}}}"#.into(),
                ]),
            ),
            (
                "lines the full parse rejects",
                lines(&[
                    prompt("u1", None, json!("Start")),
                    // A lone surrogate escape isn't valid for serde_json, so
                    // this record is missing and the chain stops at a2.
                    r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","timestamp":"2027-01-01T00:00:00Z","message":{"id":"m1","content":[{"type":"text","text":"\ud83c"}]}}"#.into(),
                    r#"{"type":"assistant","uuid":"a1b","parentUuid":"u1","timestamp":"2027-01-01T00:00:00Z","message":{"id":"m1","content":[{"type":"text","text":"\\ud83c is fine"}]}}"#.into(),
                    r#"{"type":"assistant","uuid":"a1c","parentUuid":"u1","x":1e999,"timestamp":"2027-01-02T00:00:00Z"}"#.into(),
                    prompt("u2", Some("a1b"), json!("Kept")),
                    reply("a2", "a1", "m2", "Orphan"),
                    "{\"type\":\"user\",\"uuid\":\"broken".into(),
                ]),
            ),
            (
                "only records without uuids",
                lines(&[
                    json!({"type": "api-request", "timestamp": "2026-11-30T10:00:00Z"}).to_string(),
                    json!({"type": "summary", "summary": "x"}).to_string(),
                ]),
            ),
        ];
        // Invalid UTF-8 inside a prompt.
        let mut bad = lines(&[prompt("u1", None, json!("caf@ prompt"))]);
        let at_sign = bad.iter().position(|&b| b == b'@').unwrap();
        bad.splice(at_sign..=at_sign, [0xc3, 0x28, 0xff]);
        bad.extend(lines(&[reply("a1", "u1", "m1", "fine")]));
        cases.push(("invalid UTF-8", bad));
        // A complete last line without its newline counts.
        let mut no_newline = lines(&[prompt("u1", None, json!("One"))]);
        no_newline.extend(prompt("u2", Some("u1"), json!("Two")).as_bytes());
        cases.push(("complete last line without newline", no_newline));
        cases
    }

    fn fixtures() -> Vec<PathBuf> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .collect();
        files.sort();
        files
    }

    #[test]
    fn matches_the_full_parse_on_the_fixtures() {
        let files = fixtures();
        assert!(files.len() >= 4);
        for f in &files {
            assert_eq!(light_summary(f), full_summary(f), "{}", f.display());
        }
        // The same through the cache, several files in one scan.
        let full: Vec<_> = files.iter().map(|f| full_summary(f)).collect();
        assert_eq!(Summaries::default().scan(&files), full);
    }

    #[test]
    fn matches_the_full_parse_on_synthetic_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0123abcd-session.jsonl");
        for (name, content) in cases() {
            std::fs::write(&path, &content).unwrap();
            assert_eq!(light_summary(&path), full_summary(&path), "{name}");
        }
    }

    #[test]
    fn matches_the_full_parse_while_a_file_grows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0123abcd-session.jsonl");
        for (name, content) in cases() {
            // Cut at every line end and in the middle of every line, so a
            // read sees whole lines, a torn line, or a line completed.
            let mut cuts = Vec::new();
            let mut start = 0;
            for (i, &b) in content.iter().enumerate() {
                if b == b'\n' {
                    cuts.push(start + (i - start) / 2);
                    cuts.push(i + 1);
                    start = i + 1;
                }
            }
            cuts.push(content.len());
            let summaries = Summaries::default();
            let mut f = File::create(&path).unwrap();
            let mut written = 0;
            for cut in cuts {
                if cut <= written {
                    continue;
                }
                f.write_all(&content[written..cut]).unwrap();
                written = cut;
                assert_eq!(
                    summaries.scan(std::slice::from_ref(&path)),
                    [full_summary(&path)],
                    "{name}, {cut} bytes"
                );
            }
        }
    }

    #[test]
    fn appends_cost_only_the_new_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0123abcd-session.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{}", prompt("u1", None, json!("Start"))).unwrap();
        let summaries = Summaries::default();
        let walks = |s: &Summaries| s.inner.lock().unwrap().kept[0].1.state.walk;
        summaries.scan(std::slice::from_ref(&path));
        let mut parent = "u1".to_string();
        for i in 0..20 {
            let uuid = format!("a{i}");
            writeln!(f, "{}", reply(&uuid, &parent, "m", "ok")).unwrap();
            parent = uuid;
            summaries.scan(std::slice::from_ref(&path));
            // Only the new record was walked, back to the previous leaf.
            assert_eq!(walks(&summaries), 1, "append {i}");
            let inner = summaries.inner.lock().unwrap();
            assert_eq!(
                inner.kept[0].1.offset,
                std::fs::metadata(&path).unwrap().len()
            );
        }
        writeln!(f, "{}", prompt("u2", Some(&parent), json!("More"))).unwrap();
        let got = summaries.scan(std::slice::from_ref(&path));
        assert_eq!(got, [full_summary(&path)]);
        assert_eq!(got[0].message_count, 2);
        // A branch from an older record walks the chain again.
        writeln!(f, "{}", prompt("u3", Some("u1"), json!("Rewound"))).unwrap();
        let got = summaries.scan(std::slice::from_ref(&path));
        assert_eq!(got, [full_summary(&path)]);
        assert_eq!(got[0].message_count, 2);
        assert_eq!(walks(&summaries), 2);
    }

    #[test]
    fn a_file_rewritten_in_place_with_the_same_size_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0123abcd-session.jsonl");
        let first = lines(&[
            prompt("u1", None, json!("Alpha")),
            reply("a1", "u1", "m", "x"),
        ]);
        std::fs::write(&path, &first).unwrap();
        let summaries = Summaries::default();
        assert_eq!(
            summaries.scan(std::slice::from_ref(&path))[0].title,
            "Alpha"
        );
        let second = lines(&[
            prompt("u9", None, json!("Omega")),
            reply("a9", "u9", "m", "y"),
        ]);
        assert_eq!(first.len(), second.len());
        let f = File::options().write(true).open(&path).unwrap();
        (&f).write_all(&second).unwrap();
        // Coarse mtime clocks may not tick between two quick writes.
        f.set_modified(SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        let got = summaries.scan(std::slice::from_ref(&path));
        assert_eq!(got[0].title, "Omega");
        assert_eq!(got, [full_summary(&path)]);
    }

    /// `n` sessions of about `size` bytes each under `<dir>/projects/`,
    /// modified one second apart.
    fn sessions(dir: &Path, n: usize, size: usize) -> Vec<PathBuf> {
        let proj = dir.join("projects").join("-work-proj");
        std::fs::create_dir_all(&proj).unwrap();
        (0..n)
            .map(|i| {
                let path = proj.join(format!("{i:08}-0000-4000-8000-000000000000.jsonl"));
                let mut ls = vec![prompt("u0", None, json!(format!("Session {i}")))];
                let mut parent = "u0".to_string();
                let mut size_so_far = 0;
                for j in 0.. {
                    if size_so_far >= size {
                        break;
                    }
                    let uuid = format!("r{j}");
                    let line = match j % 5 {
                        4 => prompt(&uuid, Some(&parent), json!(format!("Prompt {j}"))),
                        _ => reply(&uuid, &parent, &format!("m{j}"), &"text ".repeat(50)),
                    };
                    size_so_far += line.len();
                    ls.push(line);
                    parent = uuid;
                }
                std::fs::write(&path, lines(&ls)).unwrap();
                let mtime = SystemTime::UNIX_EPOCH
                    + std::time::Duration::from_secs(1_700_000_000 + i as u64);
                File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
                path
            })
            .collect()
    }

    #[test]
    fn a_big_scan_runs_in_parallel_and_keeps_only_the_newest_states() {
        let dir = tempfile::tempdir().unwrap();
        // 12 files of 200 kB: enough to read that the scan uses threads.
        let files = sessions(dir.path(), 12, 200_000);
        let summaries = Summaries::default();
        let got = summaries.scan(&files);
        let full: Vec<_> = files.iter().map(|f| full_summary(f)).collect();
        assert_eq!(got, full);
        assert!(got.iter().all(|s| s.message_count > 1));
        let inner = summaries.inner.lock().unwrap();
        let mut kept: Vec<&PathBuf> = inner.kept.iter().map(|(p, _)| p).collect();
        kept.sort();
        // The 8 most recently modified files.
        assert_eq!(kept, files[4..].iter().collect::<Vec<_>>());
    }

    #[test]
    fn changes_are_recorded_only_once_someone_takes_them() {
        let dir = tempfile::tempdir().unwrap();
        let files = sessions(dir.path(), 3, 2_000);
        let summaries = Summaries::default();
        let recorded = |s: &Summaries| {
            let inner = s.inner.lock().unwrap();
            inner.changed.len() + inner.removed.len()
        };
        // Nothing takes the changes: nothing piles up.
        assert_eq!(summaries.scan(&files).len(), 3);
        std::fs::remove_file(&files[2]).unwrap();
        assert_eq!(summaries.scan(&files).len(), 2);
        assert_eq!(recorded(&summaries), 0);
        // The first take reports every summary made so far...
        let changes = summaries.take_changes();
        let changed: Vec<&PathBuf> = changes.changed.iter().map(|c| &c.path).collect();
        assert_eq!(changed, files[..2].iter().collect::<Vec<_>>());
        assert_eq!(changes.changed[0].summary, full_summary(&files[0]));
        assert!(changes.removed.is_empty());
        // ...and from then on what changed since the last one.
        std::fs::remove_file(&files[1]).unwrap();
        summaries.scan(&files);
        assert_eq!(
            summaries.take_changes(),
            SummaryChanges {
                changed: Vec::new(),
                removed: vec![files[1].clone()],
            }
        );
        assert_eq!(recorded(&summaries), 0);
    }

    #[test]
    fn seeded_summaries_are_used_while_their_files_are_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let files = sessions(dir.path(), 3, 2_000);
        let adapter = ClaudeAdapter::new(ClaudeConfig {
            config_dir: Some(dir.path().to_path_buf()),
            ..ClaudeConfig::default()
        });
        // A first run summarizes everything and reports all of it.
        assert_eq!(adapter.scan_sessions().len(), 3);
        let stored = adapter.take_summary_changes();
        assert_eq!(stored.changed.len(), 3);
        assert!(stored.removed.is_empty());
        assert_eq!(adapter.take_summary_changes(), SummaryChanges::default());

        // A restart seeded with what was stored reads nothing: the titles
        // are marked to tell a seeded summary from a parsed one.
        let restarted = ClaudeAdapter::new(adapter.cfg.clone());
        restarted.seed_summaries(stored.changed.iter().cloned().map(|mut c| {
            c.summary.title = format!("seeded {}", c.summary.title);
            c
        }));
        let again = restarted.scan_sessions();
        assert_eq!(again.len(), 3);
        assert!(
            again.iter().all(|s| s.title.starts_with("seeded ")),
            "{again:?}"
        );
        assert_eq!(restarted.take_summary_changes(), SummaryChanges::default());

        // One file grows, one disappears.
        let mut f = File::options().append(true).open(&files[0]).unwrap();
        writeln!(f, "{}", prompt("late", Some("u0"), json!("Late prompt"))).unwrap();
        std::fs::remove_file(&files[2]).unwrap();
        let after = restarted.scan_sessions();
        assert_eq!(after.len(), 2);
        assert!(after.iter().any(|s| s.title == "seeded Session 1"));
        let changes = restarted.take_summary_changes();
        assert_eq!(changes.removed, [files[2].clone()]);
        assert_eq!(changes.changed.len(), 1);
        let c = &changes.changed[0];
        assert_eq!(c.path, files[0]);
        assert_eq!(c.summary, full_summary(&files[0]));
        let meta = std::fs::metadata(&files[0]).unwrap();
        let stamp = FileStamp::of(&meta);
        assert_eq!(
            (c.dev, c.ino, c.size, c.mtime_ns),
            (stamp.dev, stamp.ino, stamp.size, stamp.mtime_ns)
        );

        // A file replaced by a copy with the same size and mtime is not
        // mistaken for the seeded one.
        let fresh = ClaudeAdapter::new(adapter.cfg.clone());
        let mut entry = c.clone();
        entry.summary.title = "stale".into();
        fresh.seed_summaries([entry]);
        let copy = files[0].with_extension("tmp");
        std::fs::copy(&files[0], &copy).unwrap();
        File::options()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_modified(meta.modified().unwrap())
            .unwrap();
        std::fs::rename(&copy, &files[0]).unwrap();
        let replaced = fresh.scan_sessions();
        assert!(replaced.iter().all(|s| s.title != "stale"), "{replaced:?}");
        assert_eq!(fresh.take_summary_changes().changed.len(), 2);
    }

    #[test]
    fn cached_summaries_match_on_inode_size_and_mtime_but_not_the_device() {
        let dir = tempfile::tempdir().unwrap();
        let files = sessions(dir.path(), 1, 2_000);
        let first = Summaries::default();
        first.scan(&files);
        let stored = first.take_changes().changed.remove(0);
        assert_eq!(stored.summary.title, "Session 0");

        // Whether a restart seeded with `stored`, edited, uses it: the seeded
        // title is marked, and a session summarized again is reported.
        type Edit = fn(&mut CachedSummary);
        let trusted = |edit: Edit| {
            let mut entry = stored.clone();
            entry.summary.title = "seeded".into();
            edit(&mut entry);
            let restarted = Summaries::default();
            restarted.seed([entry]);
            let used = restarted.scan(&files)[0].title == "seeded";
            assert_eq!(restarted.take_changes().changed.len(), usize::from(!used));
            used
        };
        assert!(trusted(|_| {}));
        // A btrfs subvolume, NFS or ZFS mount can get another device number
        // after a reboot, with every file the same.
        assert!(trusted(|c| c.dev = c.dev.wrapping_add(1)));
        assert!(trusted(|c| c.dev = 0));
        let changed: [(&str, Edit); 6] = [
            ("inode", |c| c.ino = c.ino.wrapping_add(1)),
            ("larger size", |c| c.size += 1),
            ("smaller size", |c| c.size -= 1),
            ("newer mtime", |c| c.mtime_ns += 1),
            ("older mtime", |c| c.mtime_ns -= 1),
            ("mtime and device", |c| {
                c.mtime_ns += 1_000_000_000;
                c.dev = c.dev.wrapping_add(1);
            }),
        ];
        for (what, edit) in changed {
            assert!(!trusted(edit), "{what}");
        }

        // The in-memory cache follows the same rule as seeded entries.
        let summaries = Summaries::default();
        let mark = |s: &Summaries, edit: fn(&mut FileStamp)| {
            let mut inner = s.inner.lock().unwrap();
            let (stamp, summary) = inner.cached.get_mut(&files[0]).unwrap();
            edit(stamp);
            summary.title = "cached".into();
        };
        summaries.scan(&files);
        mark(&summaries, |s| s.dev = s.dev.wrapping_add(1));
        assert_eq!(summaries.scan(&files)[0].title, "cached");
        mark(&summaries, |s| s.ino = s.ino.wrapping_add(1));
        assert_eq!(summaries.scan(&files)[0].title, "Session 0");
    }

    /// [`SUMMARY_FORMAT`] when [`PINNED`] was last updated.
    const PINNED_FORMAT: u32 = 1;

    /// (session, session_id, title, message_count, updated_at, cwd)
    type Pin<S> = (S, S, S, u32, i64, S);

    /// The summaries of the fixture files and of the synthetic sessions of
    /// [`cases`], as [`current_pins`] makes them. One row per line, as the
    /// failing test prints them.
    #[rustfmt::skip]
    const PINNED: &[Pin<&str>] = &[
        ("fixtures/branches.jsonl", "branches", "Renamed", 2, 1796032800000, "/work/proj"),
        ("fixtures/compact.jsonl", "compact", "Old question", 2, 1796032800000, "/work/proj"),
        ("fixtures/simple.jsonl", "simple", "Review this PR", 2, 1796033103000, "/work/proj"),
        ("fixtures/tools.jsonl", "tools", "Look around", 2, 1796032800000, "/work/proj"),
        ("empty", "0123abcd-session", "Untitled", 0, 1700000000000, ""),
        ("custom title, last one wins", "0123abcd-session", "Second", 1, 1796032800000, "/work/proj"),
        ("compaction bridged by logicalParentUuid", "0123abcd-session", "Old question spanning lines", 2, 1796032800000, "/work/proj"),
        ("sidechains are not the session", "0123abcd-session", "Main prompt", 1, 1796032800000, "/work/proj"),
        ("meta records and attachment-only prompts", "0123abcd-session", "[image]", 2, 1796032800000, "/work/proj"),
        ("interrupted prompts and slash commands", "0123abcd-session", "Real prompt", 3, 1796032800000, "/work/proj"),
        ("timestamps with offsets, without fractions, and broken", "0123abcd-session", "one", 1, 1796083200000, "/work/proj"),
        ("no timestamps at all", "0123abcd-session", "one", 1, 1700000000000, "/work/proj"),
        ("rewind: the newest prompt branches from an older record", "0123abcd-session", "Start", 2, 1796032800000, "/work/proj"),
        ("parallel tool calls", "0123abcd-session", "Run things", 2, 1796032800000, "/work/proj"),
        ("duplicate uuids and a cycle", "0123abcd-session", "First", 4, 1796032800000, "/work/proj"),
        ("fields of the wrong type and duplicate keys", "0123abcd-session", "Prompt", 5, 1796032800000, "/late"),
        ("lines the full parse rejects", "0123abcd-session", "Untitled", 0, 1798761600000, "/work/proj"),
        ("only records without uuids", "0123abcd-session", "Untitled", 0, 1796032800000, ""),
        ("invalid UTF-8", "0123abcd-session", "caf\u{fffd}(\u{fffd} prompt", 1, 1796032800000, "/work/proj"),
        ("complete last line without newline", "0123abcd-session", "One", 2, 1796032800000, "/work/proj"),
    ];

    /// Summarizes each fixture file and each synthetic session of [`cases`]
    /// in a directory of its own, the file's mtime fixed (it is the
    /// `updated_at` of a session without timestamps).
    fn current_pins() -> Vec<Pin<String>> {
        let dir = tempfile::tempdir().unwrap();
        let mut sources: Vec<(String, String, Vec<u8>)> = fixtures()
            .iter()
            .map(|f| {
                let name = f.file_name().unwrap().to_string_lossy().into_owned();
                (format!("fixtures/{name}"), name, std::fs::read(f).unwrap())
            })
            .collect();
        sources.extend(cases().into_iter().map(|(case, content)| {
            let file = "0123abcd-session.jsonl".to_string();
            (case.to_string(), file, content)
        }));
        let mtime = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let files: Vec<PathBuf> = sources
            .iter()
            .enumerate()
            .map(|(i, (_, file, content))| {
                let sub = dir.path().join(i.to_string());
                std::fs::create_dir(&sub).unwrap();
                let path = sub.join(file);
                std::fs::write(&path, content).unwrap();
                let f = File::options().write(true).open(&path).unwrap();
                f.set_modified(mtime).unwrap();
                path
            })
            .collect();
        let summaries = Summaries::default().scan(&files);
        assert_eq!(summaries.len(), files.len());
        sources
            .into_iter()
            .zip(summaries)
            .map(|((name, _, _), s)| {
                let (id, count, at) = (s.session_id, s.message_count, s.updated_at);
                (name, id, s.title, count, at, s.cwd)
            })
            .collect()
    }

    /// A daemon trusts a stored summary for as long as its file is
    /// unchanged, so a change to how summaries are made must come with a
    /// new [`SUMMARY_FORMAT`], or stored titles and counts stay stale.
    #[test]
    fn summary_format_is_bumped_when_the_summaries_change() {
        let now = current_pins();
        let pinned: Vec<Pin<String>> = PINNED
            .iter()
            .map(|&(n, id, t, c, at, cwd)| (n.into(), id.into(), t.into(), c, at, cwd.into()))
            .collect();
        if now != pinned {
            let mut diff = String::new();
            for p in &pinned {
                match now.iter().find(|n| n.0 == p.0) {
                    Some(n) if n == p => {}
                    Some(n) => diff += &format!("  was {p:?}\n  now {n:?}\n"),
                    None => diff += &format!("  gone {p:?}\n"),
                }
            }
            for n in now.iter().filter(|n| !pinned.iter().any(|p| p.0 == n.0)) {
                diff += &format!("  new {n:?}\n");
            }
            // String literals with anything but printable ASCII escaped.
            let lit = |s: &str| format!("\"{}\"", s.escape_default());
            let table: String = now
                .iter()
                .map(|(n, id, t, c, at, cwd)| {
                    let (n, id, t, cwd) = (lit(n), lit(id), lit(t), lit(cwd));
                    format!("        ({n}, {id}, {t}, {c}, {at}, {cwd}),\n")
                })
                .collect();
            panic!(
                "The summaries of the test sessions changed:\n{diff}\n\
                 If how a summary is made changed (title, message count, cwd or \
                 updated_at rules), bump SUMMARY_FORMAT (now {SUMMARY_FORMAT}) in \
                 crates/burrow-adapter/src/claude/summary.rs: daemons keep stored \
                 summaries while their files are unchanged, so without a bump \
                 their titles and counts stay stale. Then update the pinned \
                 values in this test: set PINNED_FORMAT to the new SUMMARY_FORMAT \
                 and PINNED to:\n\
                 const PINNED: &[Pin<&str>] = &[\n{table}    ];\n\
                 (If you only added or edited a test session, update PINNED alone.)"
            );
        }
        assert_eq!(
            PINNED_FORMAT, SUMMARY_FORMAT,
            "SUMMARY_FORMAT was bumped: set PINNED_FORMAT to {SUMMARY_FORMAT} \
             once PINNED holds the summaries it makes"
        );
    }
}
