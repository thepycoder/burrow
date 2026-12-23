//! Naming a conversation: each backend asks its own small model, in a
//! one-off run that keeps no session ([`crate::AgentAdapter::title`]).
//! This holds what they share: the instructions, running the CLI, and
//! cleaning what the model said.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

/// What the model is told, before the conversation.
pub const INSTRUCTIONS: &str = "You name conversations. Reply with a title of 2 to 4 words that \
says what the conversation below is about, so it can be told apart from others in a list. \
Title case. No quotes, no punctuation at the end, nothing else.";

/// Starts every prompt Burrow sends to name a conversation, so a backend
/// that keeps the session anyway can recognise and hide it.
pub const MARKER: &str = "[Burrow: name this conversation]";

/// [`MARKER`] for the prompts that file sessions into topics.
pub const FILING_MARKER: &str = "[Burrow: file these sessions]";

/// [`MARKER`] for the prompts that write a topic's status.
pub const STATUS_MARKER: &str = "[Burrow: write a status]";

/// [`MARKER`] for the prompts that write a thread's gist.
pub const GIST_MARKER: &str = "[Burrow: write a gist]";

/// [`MARKER`] for the prompts that judge whether a thread waits on the user.
pub const WAITING_MARKER: &str = "[Burrow: does this wait on the person]";

/// Every marker above.
pub const MARKERS: [&str; 5] = [
    MARKER,
    FILING_MARKER,
    STATUS_MARKER,
    GIST_MARKER,
    WAITING_MARKER,
];

/// Whether a session's title or first prompt is one of Burrow's own.
pub fn is_own(text: &str) -> bool {
    MARKERS.iter().any(|m| text.starts_with(m))
}

/// The whole prompt, for a CLI that takes no separate system prompt.
pub fn prompt(digest: &str) -> String {
    format!("{MARKER}\n{INSTRUCTIONS}\n\n<conversation>\n{digest}\n</conversation>")
}

/// How long a title may take before it's given up.
pub const TIMEOUT: Duration = Duration::from_secs(90);

/// Runs `cmd` with `input` on stdin and returns its stdout, or an error
/// with the end of its stderr.
pub async fn run(mut cmd: tokio::process::Command, input: &str) -> anyhow::Result<String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    let input = input.to_string();
    let feed = tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
    });
    let out = tokio::time::timeout(TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("no answer after {}s", TIMEOUT.as_secs()))??;
    let _ = feed.await;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.lines().rev().take(3).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        anyhow::bail!("exited with {}: {}", out.status, tail.join(" / "));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The title in what the model said: its first non-empty line, without
/// markdown, a "Title:" label, quotes or a final full stop; at most six
/// words. `None` when nothing is left.
pub fn clean(reply: &str) -> Option<String> {
    let line = reply.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut t = line.trim_start_matches(['#', '*', '-', '>', ' ']).trim();
    for p in ["Title:", "title:", "TITLE:"] {
        if let Some(rest) = t.strip_prefix(p) {
            t = rest.trim();
        }
    }
    let strip = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\''
                    | '`'
                    | '*'
                    | '_'
                    | '.'
                    | ':'
                    | ';'
                    | ','
                    | '\u{201c}'
                    | '\u{201d}'
                    | '\u{2018}'
                    | '\u{2019}'
            )
    };
    let t = t.trim_matches(strip);
    let words: Vec<&str> = t.split_whitespace().take(6).collect();
    let t = words.join(" ");
    let t: String = t.chars().take(60).collect();
    (!t.is_empty()).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_replies() {
        assert_eq!(
            clean("Rust Lifetimes Explained\n").as_deref(),
            Some("Rust Lifetimes Explained")
        );
        assert_eq!(
            clean("\n**Title:** \"Rust Lifetimes\".").as_deref(),
            Some("Rust Lifetimes")
        );
        assert_eq!(
            clean("# Sorting Big Files").as_deref(),
            Some("Sorting Big Files")
        );
        assert_eq!(
            clean("One two three four five six seven eight").as_deref(),
            Some("One two three four five six")
        );
        assert_eq!(clean("  \n \"\" \n"), None);
        assert_eq!(clean(""), None);
    }

    #[test]
    fn prompt_starts_with_the_marker() {
        assert!(prompt("User: hi").starts_with(MARKER));
    }
}
