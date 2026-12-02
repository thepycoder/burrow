//! Strip Claude Code plumbing that leaks into `user` records as literal markup.
//!
//! Ported (simplified) from Agentree `electron/transcripts.ts` `cleanText` (MIT).
//! Deliberately a short allow-list of known wrapper tags, not "remove anything
//! angle-bracketed": conversations are full of real `<doc>`-style markup.
//!
//! The output is what the UI renders and what anchor offsets index into, so
//! this must stay deterministic. Changing it invalidates stored offsets for
//! *user* messages (assistant text is never cleaned); re-anchoring by quote
//! (SPEC §4) covers that case.

use std::sync::LazyLock;

use regex::Regex;

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap());
static DROP_BLOCKS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<local-command-caveat>.*?</local-command-caveat>|<system-reminder>.*?</system-reminder>")
        .unwrap()
});
static SYSTEM_NOTIF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[SYSTEM NOTIFICATION - NOT USER INPUT\][^\n]*(?:\n[^\n]+)*").unwrap()
});
static TASK_NOTIF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<task-notification>(.*?)</task-notification>").unwrap());
static SUMMARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<summary>(.*?)</summary>").unwrap());

const WRAPPERS: &[&str] = &[
    "local-command-stdout",
    "local-command-stderr",
    "command-name",
    "command-message",
    "command-args",
    "user-prompt-submit-hook",
    "bash-input",
    "bash-stdout",
    "bash-stderr",
];

static UNWRAP_BLOCKS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    WRAPPERS
        .iter()
        .map(|t| Regex::new(&format!(r"(?s)<{t}>(.*?)</{t}>")).unwrap())
        .collect()
});
static UNWRAP_STRAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"</?(?:{})>", WRAPPERS.join("|"))).unwrap());
static TRAILING_WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)[ \t]+$").unwrap());
static MANY_NL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleaned {
    pub text: String,
    /// Nothing but harness wrappers (slash command plumbing): not a real prompt.
    pub synthetic: bool,
}

pub fn clean_text(s: &str) -> Cleaned {
    let mut out = ANSI.replace_all(s, "").into_owned();
    out = DROP_BLOCKS.replace_all(&out, "").into_owned();
    out = SYSTEM_NOTIF.replace_all(&out, "").into_owned();
    // A turn Claude Code started for a background task's result, not the
    // user: a notice, like slash command plumbing.
    let task_only = TASK_NOTIF.is_match(&out) && TASK_NOTIF.replace_all(&out, "").trim().is_empty();
    out = TASK_NOTIF
        .replace_all(&out, |c: &regex::Captures| {
            let inner = &c[1];
            SUMMARY
                .captures(inner)
                .map(|m| m[1].trim().to_string())
                .unwrap_or_else(|| "[background task update]".to_string())
        })
        .into_owned();

    // A record that is nothing but wrapper blocks (a slash command) is rebuilt
    // from the trimmed inners; otherwise unwrap in place.
    let mut inners = Vec::new();
    let mut stripped = out.clone();
    for re in UNWRAP_BLOCKS.iter() {
        for c in re.captures_iter(&out) {
            inners.push((c.get(0).unwrap().start(), c[1].trim().to_string()));
        }
        stripped = re.replace_all(&stripped, "").into_owned();
    }
    let synthetic = !inners.is_empty() && stripped.trim().is_empty();
    if synthetic {
        inners.sort_by_key(|(pos, _)| *pos);
        out = inners
            .into_iter()
            .map(|(_, s)| s)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    } else {
        for re in UNWRAP_BLOCKS.iter() {
            out = re
                .replace_all(&out, |c: &regex::Captures| c[1].trim().to_string())
                .into_owned();
        }
    }
    out = UNWRAP_STRAY.replace_all(&out, "").into_owned();
    out = TRAILING_WS.replace_all(&out, "").into_owned();
    out = MANY_NL.replace_all(&out, "\n\n").into_owned();
    Cleaned {
        text: out.trim().to_string(),
        synthetic: synthetic || task_only,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_system_reminders() {
        let c = clean_text("hello <system-reminder>secret\nstuff</system-reminder> world");
        assert_eq!(c.text, "hello  world");
        assert!(!c.synthetic);
    }

    #[test]
    fn slash_command_is_synthetic() {
        let c = clean_text(
            "<command-name>/model</command-name>\n            <command-message>model</command-message>\n            <command-args></command-args>",
        );
        assert_eq!(c.text, "/model\nmodel");
        assert!(c.synthetic);
    }

    #[test]
    fn keeps_real_markup() {
        let c = clean_text("render <doc>x</doc> please");
        assert_eq!(c.text, "render <doc>x</doc> please");
    }

    #[test]
    fn task_notification_becomes_summary() {
        let c = clean_text(
            "<task-notification><task-id>1</task-id><summary>Build done</summary></task-notification>",
        );
        assert_eq!(c.text, "Build done");
        // Nothing else in the record: Claude Code's own turn, not a prompt.
        assert!(c.synthetic);
        // Quoted inside a real prompt, it stays part of the prompt.
        let c = clean_text(
            "Why did this fail?\n<task-notification><summary>Build failed</summary></task-notification>",
        );
        assert_eq!(c.text, "Why did this fail?\nBuild failed");
        assert!(!c.synthetic);
    }

    #[test]
    fn strips_ansi_and_collapses_newlines() {
        let c = clean_text("\x1b[1mbold\x1b[0m\n\n\n\nnext   ");
        assert_eq!(c.text, "bold\n\nnext");
    }
}
