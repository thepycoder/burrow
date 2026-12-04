//! Dictation: the composer's microphone button. A command-line recorder
//! writes Ogg/Opus (ffmpeg) or 16 kHz mono WAV to a file only the user can
//! read; stopping sends it to
//! burrowd (`ClientMsg::Transcribe`), and the words it answers with are
//! typed into the composer at the caret.
//!
//! Native only. The daemon does the speech to text, so the button shows only
//! when its Snapshot lists `features::DICTATION` and a recorder is installed.
//! The button's phases are one explicit enum, [`Dictation`].

use std::fs::OpenOptions;
use std::hash::{BuildHasher, RandomState};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use base64::Engine;
use burrow_protocol::{ClientMsg, MAX_AUDIO_BYTES, ServerEvent, features};
use rune::{Chord, ChordKey, ChordMod, Key, KeyEvent, TextEdit, Tx};

use crate::State;

/// Starts and stops recording from anywhere in the window (Ctrl+Shift+Space).
pub const SHORTCUT: Chord = Chord::new(ChordKey::Char(' '))
    .with(ChordMod::Primary)
    .with(ChordMod::Shift);

/// A recording stops and is sent at this length (seconds): room for a long
/// spoken monologue, well inside what the providers transcribe in one
/// request (Voxtral reads ~87 min), and a cap on a forgotten microphone.
const MAX_SECS: f64 = 3600.0;

/// A recording stops and is sent once its file reaches this size, short of
/// [`MAX_AUDIO_BYTES`]: a WAV recorder gets there after ~12 minutes.
const MAX_FILE_BYTES: u64 = MAX_AUDIO_BYTES as u64 - 512 * 1024;

/// Recorders looked for on PATH, in order. ffmpeg encodes Opus as it
/// records (24 kbit/s, ~11 MB an hour), so an hour fits under
/// [`MAX_AUDIO_BYTES`]; `-f ogg` because the file is named `.wav` for the
/// others. They write 16 kHz mono 16-bit WAV, what speech-to-text models
/// take without resampling (~32 KB/s, ~12 minutes under the size limit).
const RECORDERS: [&str; 4] = [
    "ffmpeg -nostdin -loglevel error -y -f pulse -i default -ac 1 -ar 16000 -c:a libopus -b:a 24k -application voip -f ogg {file}",
    "pw-record --rate 16000 --channels 1 --format s16 {file}",
    "parecord --rate=16000 --channels=1 --format=s16le --file-format=wav {file}",
    "arecord -q -f S16_LE -r 16000 -c 1 -t wav {file}",
];

/// A WAV header alone: nothing was recorded.
const WAV_HEADER: u64 = 44;

/// Runs a recorder under coreutils' `timeout`, so it never outlives a
/// crashed or killed window by much more than [`MAX_SECS`]. SIGINT, like a
/// normal stop, so the WAV header is still finished. `--foreground`: timeout
/// passes a signal on to its child alone, not again to the whole group, so
/// the recorder gets one SIGINT. ffmpeg takes a second one as "exit now" and
/// drops what it hasn't written, which can be the whole recording.
const GUARD: [&str; 5] = ["timeout", "--foreground", "-s", "INT", "3610"];

/// A recorder command line; `{file}` stands for the WAV file to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorder {
    argv: Vec<String>,
    /// Run under [`GUARD`].
    guarded: bool,
}

impl Recorder {
    /// `BURROW_RECORDER` (a command line with `{file}`), else the first of
    /// ffmpeg, pw-record, parecord and arecord on PATH; guarded where `timeout` is
    /// installed.
    pub fn detect() -> Option<Recorder> {
        let template = rune::env::var("BURROW_RECORDER").or_else(|| {
            RECORDERS
                .into_iter()
                .find(|t| t.split_whitespace().next().is_some_and(on_path))
                .map(str::to_string)
        })?;
        let guarded = on_path(GUARD[0]);
        Recorder::from_template(&template).map(|r| Recorder { guarded, ..r })
    }

    /// Splits a command line on whitespace (no quoting: point it at a
    /// script for anything fancier). Without `{file}`, the file goes last.
    pub fn from_template(template: &str) -> Option<Recorder> {
        let mut argv: Vec<String> = template.split_whitespace().map(str::to_string).collect();
        if argv.is_empty() {
            return None;
        }
        if !argv.iter().any(|a| a.contains("{file}")) {
            argv.push("{file}".into());
        }
        Some(Recorder {
            argv,
            guarded: false,
        })
    }

    /// The program's name, for messages.
    fn name(&self) -> &str {
        self.argv[0].rsplit('/').next().unwrap_or_default()
    }

    /// Starts recording into `file`. In its own process group, so a stop
    /// that doesn't finish in time can kill whatever it runs.
    fn spawn(&self, file: &Path) -> std::io::Result<Child> {
        let file = file.to_string_lossy();
        let guard = GUARD.iter().filter(|_| self.guarded).map(|a| a.to_string());
        let mut argv = guard.chain(self.argv.iter().map(|a| a.replace("{file}", &file)));
        let mut cmd = Command::new(argv.next().unwrap_or_default());
        cmd.args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd.spawn()
    }
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|dir| dir.join(program).is_file()))
}

/// The dictation button's phases.
#[derive(Debug, Default)]
pub enum Dictation {
    #[default]
    Idle,
    /// The recorder runs. `since` is on the window clock (`Tx::clock`);
    /// `secs` is the elapsed time shown, advanced by `poll`.
    Recording {
        since: f64,
        secs: u64,
        child: Child,
        path: PathBuf,
    },
    /// The recording was sent; waiting for the `Transcription` answering
    /// `req`. `on_socket`: it has gone out on a connection, so that
    /// connection dropping loses the answer. Sent while disconnected, it
    /// waits in the outbox and goes out first on the next connection.
    /// `send_to`: Send was pressed while recording or transcribing, so the
    /// words go out as soon as they're typed in, if the composer still
    /// belongs to this draft (`State::draft_key`) by then.
    Transcribing {
        req: u64,
        on_socket: bool,
        send_to: Option<String>,
    },
}

impl State {
    /// The mic shows: the daemon transcribes and a recorder is installed.
    pub fn can_dictate(&self) -> bool {
        self.recorder.is_some() && self.model.has_feature(features::DICTATION)
    }

    /// The mic button (or the shortcut): starts recording, or stops and
    /// sends. Nothing while a transcription is on its way.
    pub fn toggle_dictation(&mut self, tx: &mut Tx) {
        match self.dictation {
            Dictation::Idle => self.start_dictation(tx.clock()),
            Dictation::Recording { .. } => self.finish_dictation(false),
            Dictation::Transcribing { .. } => {}
        }
    }

    /// The Branch button's mic part: the pending branch opens as with
    /// Branch, and recording starts for its question.
    pub fn branch_by_voice(&mut self, tx: &mut Tx) {
        self.start_branch(tx);
        if self.branch.is_some() {
            self.dictate_now(tx);
        }
    }

    /// The Comment button's mic part: the passage is marked and its popover
    /// opens as with Comment, and recording starts for the remark.
    pub fn comment_by_voice(&mut self, tx: &mut Tx) {
        if self.selected_text.is_some() {
            self.comment(tx);
            self.dictate_now(tx);
        }
    }

    /// Done in a comment's popover while dictating: stops the recording
    /// (if it still runs), and the popover closes once the words are in.
    /// False when not dictating.
    pub(crate) fn stop_dictation_for_comment(&mut self) -> bool {
        match self.dictation {
            Dictation::Idle => return false,
            Dictation::Recording { .. } => self.finish_dictation(false),
            Dictation::Transcribing { .. } => {}
        }
        if matches!(self.dictation, Dictation::Idle) {
            // The recording couldn't be sent (the banner says why).
            return false;
        }
        if let Some(e) = &mut self.comment_edit {
            e.done_after_words = true;
        }
        true
    }

    /// Starts recording unless one is already going.
    fn dictate_now(&mut self, tx: &mut Tx) {
        if matches!(self.dictation, Dictation::Idle) {
            self.start_dictation(tx.clock());
        }
    }

    /// Send (the arrow or Enter) while dictating: stops the recording and
    /// sends the message once its words are in. False when not dictating,
    /// so an ordinary send goes ahead.
    pub fn send_after_dictation(&mut self) -> bool {
        match &mut self.dictation {
            Dictation::Idle => false,
            Dictation::Recording { .. } => {
                self.finish_dictation(true);
                true
            }
            Dictation::Transcribing { send_to, .. } => {
                *send_to = Some(self.draft_key.clone());
                true
            }
        }
    }

    /// Cancel (×, Escape): drops the recording unsent, or stops waiting for
    /// a transcription (its answer is then ignored).
    pub fn cancel_dictation(&mut self) {
        if let Dictation::Recording {
            mut child, path, ..
        } = std::mem::take(&mut self.dictation)
        {
            stop(&mut child, self.guarded());
            let _ = std::fs::remove_file(path);
        }
    }

    /// The recorder runs under [`GUARD`].
    fn guarded(&self) -> bool {
        self.recorder.as_ref().is_some_and(|r| r.guarded)
    }

    fn start_dictation(&mut self, now: f64) {
        let Some(recorder) = &self.recorder else {
            return;
        };
        let started = recording_file().and_then(|path| match recorder.spawn(&path) {
            Ok(child) => Ok((child, path)),
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                Err(e)
            }
        });
        match started {
            Ok((child, path)) => {
                self.dictation = Dictation::Recording {
                    since: now,
                    secs: 0,
                    child,
                    path,
                }
            }
            Err(e) => {
                self.error = Some(format!("Couldn't start {} to record: {e}", recorder.name()))
            }
        }
    }

    /// Stops the recorder and sends what it recorded to be transcribed;
    /// `then_send`: the message goes out once the words are in.
    fn finish_dictation(&mut self, then_send: bool) {
        let Dictation::Recording {
            mut child, path, ..
        } = std::mem::take(&mut self.dictation)
        else {
            return;
        };
        stop(&mut child, self.guarded());
        let audio = encode(&path);
        let _ = std::fs::remove_file(&path);
        match audio {
            Ok(audio) => {
                let on_socket = self.model.connected;
                // The daemon tells Ogg from WAV (or a custom recorder's
                // format) by the first bytes.
                let req = self.send(ClientMsg::Transcribe { audio, mime: None });
                let send_to = then_send.then(|| self.draft_key.clone());
                self.dictation = Dictation::Transcribing {
                    req,
                    on_socket,
                    send_to,
                };
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Daemon answers: our transcription goes into the composer at the
    /// caret; an error for it (shown by the banner) ends the wait. Answers to
    /// a cancelled request are ignored.
    pub(crate) fn dictation_reply(&mut self, ev: &ServerEvent, tx: &mut Tx) {
        let Dictation::Transcribing { req, on_socket, .. } = &mut self.dictation else {
            return;
        };
        let req = *req;
        match ev {
            ServerEvent::Transcription { req: Some(r), text } if *r == req => {
                let Dictation::Transcribing { send_to, .. } = std::mem::take(&mut self.dictation)
                else {
                    return;
                };
                let words = text.trim();
                // An open comment's popover takes them, as its remark.
                if let Some(e) = &mut self.comment_edit {
                    if !words.is_empty() {
                        insert_words(&mut e.text, words);
                    }
                    if e.done_after_words {
                        self.comment_done(tx);
                    } else {
                        tx.focus("comment-input", false);
                    }
                    return;
                }
                if !words.is_empty() {
                    insert_words(&mut self.composer, words);
                    tx.focus("composer-input", false);
                }
                // Not if another thread's composer is showing by now: the
                // words wait there, typed in, for a look before sending.
                if send_to.is_some_and(|k| k == self.draft_key) {
                    self.submit(tx);
                }
            }
            ServerEvent::Error { req: Some(r), .. } if *r == req => {
                self.dictation = Dictation::Idle;
            }
            // A connection's first event: anything queued before it has
            // gone out on it. (A Snapshot mid-connection, after the daemon
            // fell behind, changes nothing: the answer still comes.)
            ServerEvent::Snapshot { .. } => *on_socket = true,
            _ => {}
        }
    }

    /// Frames queued before a connection may have gone out on it, but it
    /// dropped before its messages were handled: a transcription waiting in
    /// the outbox may have been among them, so its wait ends with that
    /// connection (`dictation_disconnected`). One whose sending broke off
    /// would go out again, but its answer can't be told from a lost one.
    pub(crate) fn dictation_answer_lost(&mut self) {
        if let Dictation::Transcribing { on_socket, .. } = &mut self.dictation {
            *on_socket = true;
        }
    }

    /// The connection dropped: a transcription sent on it will never be
    /// answered, so the wait ends. One still in the outbox keeps waiting.
    pub(crate) fn dictation_disconnected(&mut self) {
        if let Dictation::Transcribing {
            on_socket: true, ..
        } = self.dictation
        {
            self.dictation = Dictation::Idle;
            self.error = Some("The connection dropped while transcribing; dictate again.".into());
        }
    }

    /// From `poll` while recording: advances the timer once a second, sends
    /// at the length or size cap, and notices a recorder that stopped by itself (no
    /// microphone, device busy). True when something visible changed.
    pub(crate) fn tick_dictation(&mut self, now: f64, tx: &mut Tx) -> bool {
        let Dictation::Recording {
            since,
            secs,
            child,
            path,
        } = &mut self.dictation
        else {
            return false;
        };
        if let Ok(Some(status)) = child.try_wait() {
            self.recorder_ended(status);
            return true;
        }
        let elapsed = (now - *since).max(0.0);
        let size = std::fs::metadata(&*path).map_or(0, |m| m.len());
        if elapsed >= MAX_SECS || size >= MAX_FILE_BYTES {
            self.finish_dictation(false);
            return true;
        }
        let shown = elapsed as u64;
        tx.wake_at(*since + (shown + 1) as f64);
        std::mem::replace(secs, shown) != shown
    }

    /// The recorder exited on its own: send what it wrote if it ended well,
    /// else say why (its last line of stderr).
    fn recorder_ended(&mut self, status: ExitStatus) {
        if status.success() {
            self.finish_dictation(false);
            return;
        }
        if let Dictation::Recording {
            mut child, path, ..
        } = std::mem::take(&mut self.dictation)
        {
            let mut err = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut err);
            }
            let _ = std::fs::remove_file(path);
            let name = self
                .recorder
                .as_ref()
                .map_or("The recorder", Recorder::name);
            let why = err
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            self.error = Some(
                format!("{name} stopped recording ({status}). {why}")
                    .trim()
                    .to_string(),
            );
        }
    }
}

/// Escape cancels a recording; the shortcut toggles one. For the window's
/// `on_key` and the root's key preview (which sees keys typed in a field).
pub(crate) fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !s.can_dictate() {
        return false;
    }
    if SHORTCUT.matches(ev) {
        if !tx.key_repeat() {
            s.toggle_dictation(tx);
        }
        return true;
    }
    if ev.key == Key::Escape && matches!(s.dictation, Dictation::Recording { .. }) {
        s.cancel_dictation();
        return true;
    }
    false
}

/// The elapsed time as the composer shows it: `m:ss`.
pub fn clock_label(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// A fresh, empty file for a recording, readable by the user only. In the
/// private runtime directory where there is one, else the shared temp
/// directory: there under a name nobody can guess, created here (never an
/// existing file or link someone else put in its place). Recorders write
/// into it and keep its mode.
fn recording_file() -> std::io::Result<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let salt = RandomState::new().hash_one(n);
        let path = dir.join(format!(
            "burrow-dictation-{}-{n}-{salt:016x}.wav",
            std::process::id()
        ));
        let mut file = OpenOptions::new();
        file.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
        match file.open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Interrupts the recorder (SIGINT lets it finish the file), and kills its
/// process group if it hasn't ended within a second. Each process gets one
/// SIGINT: under [`GUARD`] it goes to `timeout`, which passes it on;
/// otherwise to the group, so a script and the recorder it runs both stop.
fn stop(child: &mut Child, guarded: bool) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    let leader = child.id().to_string();
    let group = format!("-{leader}");
    let signalled = Command::new("kill")
        .args(["-INT", "--", if guarded { &leader } else { &group }])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if signalled {
        let deadline = rune::time::now() + Duration::from_secs(1);
        while rune::time::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = Command::new("kill")
            .args(["-KILL", "--", &group])
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The recording as base64 for `Transcribe`, or why it can't be sent.
/// Sizes in an interrupted recorder's header may be off; the daemon copes.
fn encode(path: &Path) -> Result<String, String> {
    let len = std::fs::metadata(path).map_or(0, |m| m.len());
    if len <= WAV_HEADER {
        return Err("Nothing was recorded. Is a microphone connected?".into());
    }
    if len > MAX_AUDIO_BYTES as u64 {
        return Err(format!(
            "The recording is too long to transcribe ({} MB; the limit is {} MB).",
            len / (1024 * 1024),
            MAX_AUDIO_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("Couldn't read the recording: {e}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Types dictated words at the caret (over a selection), with a space on
/// either side where they would run into other text.
fn insert_words(edit: &mut TextEdit, words: &str) {
    let (start, end) = edit.range();
    let touches = |c: Option<char>| c.is_some_and(|c| !c.is_whitespace());
    let mut s = String::with_capacity(words.len() + 2);
    if touches(edit.text[..start].chars().next_back()) {
        s.push(' ');
    }
    s.push_str(words);
    if touches(edit.text[end..].chars().next()) {
        s.push(' ');
    }
    edit.insert(&s);
}

/// The `demo-dictation` scene: 12 s into a recording. `sleep` stands in for
/// the recorder, so no microphone is opened; it ends itself after a minute.
pub fn demo(s: &mut State) {
    s.composer = TextEdit::new("Rename the parser module, then ");
    s.recorder = Recorder::from_template("pw-record");
    if let Ok(child) = Command::new("sleep").arg("60").spawn() {
        s.dictation = Dictation::Recording {
            since: -12.0,
            secs: 12,
            child,
            // Never written: `sleep` records nothing.
            path: std::env::temp_dir().join("burrow-dictation-demo.wav"),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_name_the_file() {
        let r = Recorder::from_template("arecord -q -t wav {file}").unwrap();
        assert_eq!(r.argv, ["arecord", "-q", "-t", "wav", "{file}"]);
        let r = Recorder::from_template("rec --output={file} -c 1").unwrap();
        assert_eq!(
            r.argv,
            ["rec", "--output={file}", "-c", "1"],
            "{{file}} inside an argument counts"
        );
        let r = Recorder::from_template("  my-recorder  ").unwrap();
        assert_eq!(r.argv, ["my-recorder", "{file}"], "the file goes last");
        assert!(Recorder::from_template("   ").is_none());
        let r = Recorder::from_template("/usr/bin/pw-record {file}").unwrap();
        assert_eq!(r.name(), "pw-record");
    }

    #[test]
    fn words_go_in_at_the_caret_with_spaces() {
        let mut e = TextEdit::new("Rename it");
        insert_words(&mut e, "then test it");
        assert_eq!(e.text, "Rename it then test it");
        let mut e = TextEdit::new("Rename  it");
        e.set_caret(7);
        insert_words(&mut e, "the parser");
        assert_eq!(e.text, "Rename the parser it");
        let mut e = TextEdit::new("abc");
        e.set_caret(0);
        insert_words(&mut e, "x");
        assert_eq!(e.text, "x abc");
        let mut e = TextEdit::new("");
        insert_words(&mut e, "hello");
        assert_eq!(e.text, "hello");
    }

    #[cfg(unix)]
    #[test]
    fn recordings_go_to_fresh_private_files() {
        use std::os::unix::fs::PermissionsExt;
        let (a, b) = (recording_file().unwrap(), recording_file().unwrap());
        assert_ne!(a, b);
        let meta = std::fs::metadata(&a).unwrap();
        assert_eq!((meta.len(), meta.permissions().mode() & 0o777), (0, 0o600));
        for p in [a, b] {
            std::fs::remove_file(p).unwrap();
        }
    }

    #[test]
    fn clock_shows_minutes_and_seconds() {
        assert_eq!(clock_label(0), "0:00");
        assert_eq!(clock_label(9), "0:09");
        assert_eq!(clock_label(75), "1:15");
    }
}
