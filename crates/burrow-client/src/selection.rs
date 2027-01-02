//! Text selection → Fork request (SPEC §6.2, D11).
//!
//! The UI maps a toolkit selection to `(message_uuid, start, end)` byte
//! offsets into that message's `markdown` (see docs/RUNE-NOTES.md §3.5), then
//! calls [`check`]. If it returns Ok, show the Branch / Explain buttons; on
//! `Overlap`, flash the existing highlight instead.

use burrow_protocol::{ClientMsg, EXPLAIN_THIS, Unanchorable};

use crate::Model;

const CONTEXT_CHARS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionError {
    NoTranscript,
    NoMessage,
    /// Thinking, tool output, notices, or pre-compact / mid-turn text.
    Unanchorable(Unanchorable),
    /// Empty (or whitespace-only) selection.
    Empty,
    /// Offsets out of range or not on char boundaries.
    BadRange,
    /// Overlaps the highlight of this child (flash it).
    Overlap(String),
}

impl SelectionError {
    /// Tooltip text, if the UI wants to explain a disabled Branch button.
    pub fn explain(&self) -> &'static str {
        match self {
            SelectionError::Unanchorable(Unanchorable::PreCompact) => {
                "This text is from before the last /compact; Claude Code can't branch from there."
            }
            SelectionError::Unanchorable(Unanchorable::MidTurn) => {
                "This message was sent mid-turn; branch from the reply after it."
            }
            SelectionError::Unanchorable(Unanchorable::NotText) => {
                "Only prompts and replies can be branched from."
            }
            SelectionError::Overlap(_) => "This passage already has a branch.",
            _ => "Can't branch from this selection.",
        }
    }
}

/// A validated selection, trimmed of surrounding whitespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub thread: String,
    pub message_uuid: String,
    pub start: usize,
    pub end: usize,
    pub quote: String,
}

/// Trims whitespace at both ends of `src[start..end]`.
pub fn trim(src: &str, start: usize, end: usize) -> (usize, usize) {
    let s = &src[start..end];
    let lead = s.len() - s.trim_start().len();
    let trail = s.len() - s.trim_end().len();
    if lead + trail >= s.len() {
        (start, start)
    } else {
        (start + lead, end - trail)
    }
}

pub fn check(
    model: &Model,
    thread: &str,
    message_uuid: &str,
    start: usize,
    end: usize,
) -> Result<Selection, SelectionError> {
    let tr = model
        .transcript(thread)
        .ok_or(SelectionError::NoTranscript)?;
    let msg = tr.message(message_uuid).ok_or(SelectionError::NoMessage)?;
    if let Some(u) = msg.unanchorable {
        return Err(SelectionError::Unanchorable(u));
    }
    let src = msg.markdown.as_str();
    if start > end || end > src.len() || !src.is_char_boundary(start) || !src.is_char_boundary(end)
    {
        return Err(SelectionError::BadRange);
    }
    let (start, end) = trim(src, start, end);
    if start == end {
        return Err(SelectionError::Empty);
    }
    if let Some(c) = model.children(thread).find(|c| {
        c.anchor
            .as_ref()
            .is_some_and(|a| a.overlaps(message_uuid, start, end))
    }) {
        return Err(SelectionError::Overlap(c.id.clone()));
    }
    Ok(Selection {
        thread: thread.to_string(),
        message_uuid: message_uuid.to_string(),
        start,
        end,
        quote: src[start..end].to_string(),
    })
}

/// The Fork request for a validated selection. `question = None` is
/// "Explain this".
pub fn fork_request(model: &Model, sel: &Selection, question: Option<&str>) -> ClientMsg {
    let src = model
        .transcript(&sel.thread)
        .and_then(|t| t.message(&sel.message_uuid))
        .map(|m| m.markdown.as_str())
        .unwrap_or("");
    let prefix: String = {
        let v: Vec<char> = src
            .get(..sel.start)
            .unwrap_or("")
            .chars()
            .rev()
            .take(CONTEXT_CHARS)
            .collect();
        v.into_iter().rev().collect()
    };
    let suffix: String = src
        .get(sel.end..)
        .unwrap_or("")
        .chars()
        .take(CONTEXT_CHARS)
        .collect();
    ClientMsg::Fork {
        attachments: Vec::new(),
        parent: sel.thread.clone(),
        message_uuid: sel.message_uuid.clone(),
        start: sel.start,
        end: sel.end,
        quote: sel.quote.clone(),
        prefix,
        suffix,
        text: question
            .filter(|q| !q.trim().is_empty())
            .unwrap_or(EXPLAIN_THIS)
            .to_string(),
        backend: None,
        model: None,
        effort: None,
        permission_mode: None,
        ultracode: false,
    }
}

/// Byte offset → char offset helpers for toolkits that count chars.
pub fn byte_to_char(src: &str, byte: usize) -> usize {
    src[..byte.min(src.len())].chars().count()
}

pub fn char_to_byte(src: &str, ch: usize) -> usize {
    src.char_indices()
        .nth(ch)
        .map(|(b, _)| b)
        .unwrap_or(src.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::*;
    use burrow_protocol::{Role, ServerEvent};

    fn model() -> Model {
        let mut m = Model::new();
        put(&mut m, thread("root", None));
        put(&mut m, child("a", "root", "m1", 6, 11, "brave"));
        let mut thinking = text("m2", Role::Assistant, "hmm");
        thinking.unanchorable = Some(Unanchorable::NotText);
        m.apply_event(&ServerEvent::Transcript {
            thread: "root".into(),
            messages: vec![
                text("m1", Role::Assistant, "Hello brave new wörld\n"),
                thinking,
            ],
        });
        m
    }

    #[test]
    fn trims_and_validates() {
        let m = model();
        let src = "Hello brave new wörld\n";
        let start = src.find("new").unwrap() - 1; // include a leading space
        let s = check(&m, "root", "m1", start, src.len()).unwrap();
        assert_eq!(s.quote, "new wörld");
        assert_eq!(&src[s.start..s.end], "new wörld");
        assert_eq!(check(&m, "root", "m1", 5, 6), Err(SelectionError::Empty));
        assert_eq!(
            check(&m, "root", "m2", 0, 2),
            Err(SelectionError::Unanchorable(Unanchorable::NotText))
        );
        assert_eq!(
            check(&m, "root", "m1", 0, 999),
            Err(SelectionError::BadRange)
        );
        let w = src.find('ö').unwrap();
        assert_eq!(
            check(&m, "root", "m1", w + 1, w + 2),
            Err(SelectionError::BadRange)
        );
    }

    #[test]
    fn refuses_overlap() {
        let m = model();
        assert_eq!(
            check(&m, "root", "m1", 0, 8),
            Err(SelectionError::Overlap("a".into()))
        );
        assert!(check(&m, "root", "m1", 0, 5).is_ok(), "adjacent is fine");
    }

    #[test]
    fn builds_fork_with_context() {
        let m = model();
        let s = check(&m, "root", "m1", 12, 15).unwrap();
        match fork_request(&m, &s, None) {
            ClientMsg::Fork {
                quote,
                prefix,
                suffix,
                text,
                start,
                end,
                ..
            } => {
                assert_eq!(quote, "new");
                assert_eq!(prefix, "Hello brave ");
                assert_eq!(suffix, " wörld\n");
                assert_eq!(text, EXPLAIN_THIS);
                assert_eq!((start, end), (12, 15));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn char_byte_conversions() {
        let s = "aöb";
        assert_eq!(char_to_byte(s, 2), 3);
        assert_eq!(byte_to_char(s, 3), 2);
        assert_eq!(char_to_byte(s, 9), s.len());
    }
}
