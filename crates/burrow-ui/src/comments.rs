//! Comments (SPEC §6.2b): remarks on passages of a conversation, gathered
//! for the next message. A commented passage is marked in the text (a
//! marker-pen tint, and a small badge whose tooltip is the remark); the
//! composer shows one pill per comment. Sending puts each passage, quoted,
//! and its remark before what was typed. Nothing goes to the daemon before
//! that: comments live in the composer's draft, like its files.

use std::ops::Range;

use burrow_protocol::ThreadId;
use rune::{TextEdit, Tx};

use crate::State;

/// A remark on a passage, waiting for the next message.
#[derive(Debug, Clone, PartialEq)]
pub struct Comment {
    pub id: u64,
    /// Where the passage is marked: its thread, message and source byte
    /// range. None when the selection couldn't be mapped back to the
    /// message's source: the comment then only has its pill.
    pub at: Option<CommentAt>,
    /// The passage as selected.
    pub quote: String,
    /// What the user says about it; may be empty (just the quote).
    pub remark: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommentAt {
    pub thread: ThreadId,
    pub message: String,
    pub range: Range<usize>,
}

/// The comment whose popover is open, and its remark as being edited.
#[derive(Debug, Clone, PartialEq)]
pub struct CommentEdit {
    pub id: u64,
    pub text: TextEdit,
    /// Just made by the Comment button: cancelling drops it.
    pub fresh: bool,
    /// Done was pressed while dictating: done once the words are in.
    pub done_after_words: bool,
}

/// Key of a comment's highlight in the message text.
pub fn comment_key(id: u64) -> String {
    format!("cm-{id}")
}

/// The comments put before a message's text: each passage as a Markdown
/// quote, its remark under it (a blank line apart, or Markdown would carry
/// the remark into the quote).
pub fn compose(comments: &[Comment], text: &str) -> String {
    let mut parts: Vec<String> = comments
        .iter()
        .map(|c| {
            let mut p = crate::quote_block(&c.quote);
            let remark = c.remark.trim();
            if !remark.is_empty() {
                p.push_str("\n\n");
                p.push_str(remark);
            }
            p
        })
        .collect();
    let text = text.trim();
    if !text.is_empty() {
        parts.push(text.to_string());
    }
    parts.join("\n\n")
}

impl State {
    /// Comment (the selection toolbar): the selected passage is marked and
    /// its popover opens for the remark.
    pub fn comment(&mut self, tx: &mut Tx) {
        let Some(quote) = self.selected_text.take() else {
            return;
        };
        let at = self
            .selected_at
            .take()
            .map(|(thread, message, range)| CommentAt {
                thread,
                message,
                range,
            });
        self.next_comment += 1;
        let id = self.next_comment;
        self.comments.push(Comment {
            id,
            at,
            quote: quote.trim().to_string(),
            remark: String::new(),
        });
        self.close_comment();
        self.comment_edit = Some(CommentEdit {
            id,
            text: TextEdit::new(""),
            fresh: true,
            done_after_words: false,
        });
        self.selection = None;
        self.selection_hint = None;
        tx.clear_text_selection();
        tx.focus("comment-input", false);
        // Under a passage low on screen it would start out of view.
        tx.scroll_into_view("comment-popover");
    }

    /// Opens comment `id`'s popover (its highlight, badge or pill was
    /// clicked), scrolled into view.
    pub fn open_comment(&mut self, id: u64, tx: &mut Tx) {
        if self.comment_edit.as_ref().is_some_and(|e| e.id == id) {
            return;
        }
        let Some(c) = self.comments.iter().find(|c| c.id == id) else {
            return;
        };
        let text = TextEdit::new(c.remark.clone());
        let marked = c.at.is_some();
        self.close_comment();
        self.comment_edit = Some(CommentEdit {
            id,
            text,
            fresh: false,
            done_after_words: false,
        });
        if marked {
            tx.scroll_into_view(comment_key(id));
        }
        tx.focus("comment-input", false);
    }

    /// Done (or Enter) in the popover: keeps the remark. While dictating,
    /// stops and waits for the words first.
    pub fn comment_done(&mut self, tx: &mut Tx) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.comment_edit.is_some() && self.stop_dictation_for_comment() {
            return;
        }
        let Some(e) = self.comment_edit.take() else {
            return;
        };
        if let Some(c) = self.comments.iter_mut().find(|c| c.id == e.id) {
            c.remark = e.text.text.trim().to_string();
        }
        tx.focus("composer-input", false);
    }

    /// Escape or Cancel: leaves the remark as it was, and a comment just
    /// made goes again.
    pub fn comment_cancel(&mut self, tx: &mut Tx) {
        let Some(e) = self.comment_edit.take() else {
            return;
        };
        if e.fresh {
            self.comments.retain(|c| c.id != e.id);
        }
        tx.focus("composer-input", false);
    }

    /// Removes comment `id` (its pill's ×, or Remove in its popover).
    pub fn remove_comment(&mut self, id: u64) {
        self.comments.retain(|c| c.id != id);
        if self.comment_edit.as_ref().is_some_and(|e| e.id == id) {
            self.comment_edit = None;
        }
    }

    /// Closes the open popover, keeping what was typed in it (another
    /// comment opens, the draft changes). A fresh comment with nothing
    /// typed stays: a passage pointed at is a comment too.
    pub(crate) fn close_comment(&mut self) {
        let Some(e) = self.comment_edit.take() else {
            return;
        };
        if let Some(c) = self.comments.iter_mut().find(|c| c.id == e.id) {
            c.remark = e.text.text.trim().to_string();
        }
    }

    /// The comments marked in message `message` of `thread`: (id, source
    /// range, its popover is open).
    pub fn comments_in(&self, thread: &str, message: &str) -> Vec<(u64, Range<usize>, bool)> {
        let open = self.comment_edit.as_ref().map(|e| e.id);
        self.comments
            .iter()
            .filter_map(|c| {
                let at = c.at.as_ref()?;
                (at.thread == thread && at.message == message)
                    .then(|| (c.id, at.range.clone(), open == Some(c.id)))
            })
            .collect()
    }

    /// The comment marked at source offset `at` of a message, if any (the
    /// innermost: the one starting last).
    pub fn comment_at(&self, thread: &str, message: &str, at: usize) -> Option<u64> {
        self.comments
            .iter()
            .filter(|c| {
                c.at.as_ref().is_some_and(|a| {
                    a.thread == thread && a.message == message && a.range.contains(&at)
                })
            })
            .max_by_key(|c| c.at.as_ref().map(|a| a.range.start))
            .map(|c| c.id)
    }
}
