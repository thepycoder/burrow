//! Branches that stay on their passage, marked branches and their
//! conclusions (docs/CONCLUSIONS.md).

use super::*;
use proto::Concluding;

/// What a passage branch is told, in a note before its first message.
pub const PASSAGE_RULE: &str = "You are a side branch in Burrow, opened on the passage the user \
quoted (the `>` lines below). Stay on that passage and the user's question about it. The rest of \
the conversation above is background: its open tasks and next steps belong to the thread this \
branch came from, not to you, unless the user asks. When the user is satisfied, they may ask you \
for a conclusion, which goes back to that thread.";

/// What a checkpoint branch is told.
pub const CHECKPOINT_RULE: &str = "You are a branch in Burrow, one of possibly several taken from \
this point of the conversation, each following one direction. Follow the user's question; don't \
work through the rest of the list above unless asked. When the user is satisfied, they may ask \
you for a conclusion, which goes back to the thread this branch came from.";

/// Whether `id` has marked branches whose conclusion is still to come.
pub(super) fn waits_for_branches(st: &State, id: &str) -> bool {
    st.threads
        .values()
        .any(|c| c.parent_id.as_deref() == Some(id) && c.conclusion_pending())
}

/// A branch, not a root or a session continued on another agent.
fn check_branch(t: &Thread) -> ApiResult<()> {
    match &t.anchor {
        Some(a) if !a.handover => Ok(()),
        _ => Err(ApiError::new(
            ErrorCode::BadRequest,
            "only a branch has a conclusion for the thread above",
        )),
    }
}

/// The reply of `view`'s turn `turn`: its last text record, and all its text.
fn reply_of(view: &[Message], turn: u32) -> Option<(proto::RecordUuid, String)> {
    let texts: Vec<&Message> = view
        .iter()
        .filter(|m| m.turn == turn && m.role == Role::Assistant && m.kind == MessageKind::Text)
        .filter(|m| !m.markdown.trim().is_empty())
        .collect();
    let last = texts.last()?;
    let text = texts
        .iter()
        .map(|m| m.markdown.trim())
        .collect::<Vec<_>>()
        .join("\n\n");
    Some((last.uuid.clone(), text))
}

impl Daemon {
    pub(super) fn waits_for_branches(&self, id: &str) -> bool {
        waits_for_branches(&self.0.st.lock().unwrap(), id)
    }

    /// The prompt for a message the user sends in `id`, with the note about
    /// its marked branches in front.
    pub(super) async fn outgoing(
        &self,
        id: &str,
        text: &str,
        attachments: &[String],
    ) -> ApiResult<Prompt> {
        match self.branch_note(id) {
            Some(note) => build_prompt(&proto::with_note(&note, text), attachments).await,
            None => build_prompt(text, attachments).await,
        }
    }

    /// Starts a turn; with `conclusion`, its reply is the thread's conclusion.
    pub(super) fn begin_turn(&self, id: &str, prompt: &Prompt, conclusion: bool) -> ApiResult<()> {
        if conclusion {
            self.0
                .st
                .lock()
                .unwrap()
                .conclusion_turns
                .insert(id.to_string());
            self.amend(id, |t| t.concluding = Some(Concluding::Writing));
        }
        let res = self.start_turn(id, prompt);
        if let Err(e) = &res
            && conclusion
        {
            self.0.st.lock().unwrap().conclusion_turns.remove(id);
            self.amend(id, |t| {
                t.concluding = Some(Concluding::Failed {
                    error: e.message.clone(),
                })
            });
            self.release_parent(id);
        }
        res
    }

    /// The note in front of a message to `parent_id`: one entry per marked
    /// branch it may read, with a conclusion in full the first time it is
    /// new (remembered in `Thread::conclusion_sent`). `None`: none marked.
    fn branch_note(&self, parent_id: &str) -> Option<String> {
        let (note, sent) = {
            let st = self.0.st.lock().unwrap();
            let parent = st.threads.get(parent_id)?;
            let access = &self.0.cfg.access;
            let mut kids: Vec<&Thread> = st
                .threads
                .values()
                .filter(|c| c.parent_id.as_deref() == Some(parent_id) && c.marked)
                .filter(|c| c.anchor.as_ref().is_some_and(|a| !a.handover))
                .filter(|c| access.may_see(&parent.backend, c))
                .collect();
            if kids.is_empty() {
                return None;
            }
            kids.sort_by_key(|c| c.created_at);
            let mut out = String::from(
                "The user marked these branches of this conversation for you. \
                 burrow_read_conclusion(id) reads a branch's conclusion again, \
                 burrow_read_thread(id) the whole branch.\n",
            );
            let mut sent = Vec::new();
            for k in kids {
                let a = k.anchor.as_ref().expect("filtered");
                let name = k
                    .title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .map(|t| excerpt(t, 80))
                    .unwrap_or_else(|| excerpt(k.question.as_deref().unwrap_or("untitled"), 80));
                let on = if a.checkpoint {
                    "a checkpoint branch".to_string()
                } else {
                    format!("on the passage {:?}", excerpt(&a.quote, 100))
                };
                out.push_str(&format!("\n- Branch {name:?} ({on}; id {})", k.id));
                match (&k.concluding, &k.conclusion) {
                    (Some(Concluding::Waiting | Concluding::Writing), _) => {
                        out.push_str(": its conclusion is still being written.")
                    }
                    (Some(Concluding::Failed { error }), _) => out.push_str(&format!(
                        ": writing its conclusion failed ({}). Read the branch itself if you need it.",
                        excerpt(error, 200)
                    )),
                    (None, Some(c)) if k.conclusion_sent.as_deref() != Some(&c.message_uuid) => {
                        sent.push((k.id.clone(), c.message_uuid.clone()));
                        out.push_str(&format!(". Its conclusion:\n\n{}\n", c.text.trim()));
                    }
                    (None, Some(_)) => {
                        out.push_str(": its conclusion is earlier in this conversation, unchanged.")
                    }
                    (None, None) => out.push_str(": no conclusion yet."),
                }
                if k.conclusion.as_ref().is_some_and(|c| c.stale) {
                    out.push_str(" The branch went on after its conclusion.");
                }
                if k.state.is_busy() && !k.conclusion_pending() {
                    out.push_str(" It is still running.");
                }
            }
            (out, sent)
        };
        for (kid, uuid) in sent {
            self.amend(&kid, |t| t.conclusion_sent = Some(uuid));
        }
        Some(note)
    }

    /// Lets messages held in `id`'s parent go out, if nothing else holds them.
    pub(super) fn release_parent(&self, id: &str) {
        let Some(parent) = self.thread(id).and_then(|t| t.parent_id) else {
            return;
        };
        let d = self.clone();
        tokio::spawn(async move { d.deliver_held(&parent).await });
    }

    /// After a turn of `id`: a conclusion turn's reply becomes the
    /// conclusion; an ordinary one outdates it, and starts a conclusion
    /// asked for meanwhile.
    pub(super) async fn conclusion_after_turn(&self, id: &str, failed: bool) {
        let was = self.0.st.lock().unwrap().conclusion_turns.remove(id);
        let Some(t) = self.thread(id) else { return };
        if was {
            let reply = if failed {
                Err(t
                    .error
                    .clone()
                    .unwrap_or_else(|| "The turn was stopped.".into()))
            } else {
                match self.read_view(&t).await {
                    Ok(view) => view
                        .iter()
                        .rev()
                        .find(|m| m.role == Role::Assistant)
                        .and_then(|m| reply_of(&view, m.turn))
                        .ok_or_else(|| "The branch gave no reply.".to_string()),
                    Err(e) => Err(format!("{e:#}")),
                }
            };
            self.amend(id, |t| match reply {
                Ok((uuid, text)) => {
                    t.concluding = None;
                    t.conclusion = Some(proto::Conclusion {
                        message_uuid: uuid,
                        text,
                        at: now_ms(),
                        stale: false,
                    });
                }
                Err(error) => t.concluding = Some(Concluding::Failed { error }),
            });
            self.release_parent(id);
            return;
        }
        if !failed && t.conclusion.as_ref().is_some_and(|c| !c.stale) {
            self.amend(id, |t| {
                if let Some(c) = t.conclusion.as_mut() {
                    c.stale = true;
                }
            });
        }
        // Asked during the turn: written now, after what the user queued.
        if matches!(t.concluding, Some(Concluding::Waiting)) && t.queued.is_empty() {
            self.amend(id, |t| t.concluding = None);
            if let Err(e) = self.conclude(id).await {
                self.amend(id, |t| {
                    t.concluding = Some(Concluding::Failed { error: e.message })
                });
                self.release_parent(id);
            }
        }
    }

    /// Marks branch `id` for its parent, or unmarks it. Marking one with no
    /// conclusion asks for it.
    pub async fn set_marked(&self, id: &str, on: bool) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        check_branch(&t)?;
        let parent = t
            .parent_id
            .as_deref()
            .and_then(|p| self.thread(p))
            .ok_or_else(|| ApiError::not_found("parent thread"))?;
        if on && !self.0.cfg.access.may_see(&parent.backend, &t) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!(
                    "{} may not read this branch (a work session), so it can't be marked for it",
                    backends::label(&parent.backend)
                ),
            ));
        }
        self.amend(id, |t| t.marked = on);
        if !on {
            self.release_parent(id);
        } else if t.conclusion.is_none()
            && !matches!(
                t.concluding,
                Some(Concluding::Waiting | Concluding::Writing)
            )
        {
            self.conclude(id).await?;
        }
        Ok(())
    }

    /// Asks branch `id` for its conclusion: a visible turn of its own, now
    /// or when the running turn ends.
    pub async fn conclude(&self, id: &str) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        check_branch(&t)?;
        if matches!(
            t.concluding,
            Some(Concluding::Waiting | Concluding::Writing)
        ) {
            return Ok(());
        }
        let busy = {
            let st = self.0.st.lock().unwrap();
            turn_pending(&st, id)
                || !t.queued.is_empty()
                || st
                    .live
                    .get(id)
                    .is_some_and(|l| !l.unanswered.is_empty() || l.rewinding.is_some())
        };
        if busy {
            self.amend(id, |t| t.concluding = Some(Concluding::Waiting));
            return Ok(());
        }
        // Boxed with `Send`: this runs from the end of a turn, which a
        // send's spawn leads back to.
        if let Err(e) = self
            .resume_and_send(id, proto::CONCLUDE_PROMPT, &[], false)
            .await
        {
            self.amend(id, |t| {
                t.concluding = Some(Concluding::Failed {
                    error: e.message.clone(),
                })
            });
            self.release_parent(id);
            return Err(e);
        }
        Ok(())
    }

    /// Makes reply `uuid` (with the rest of its turn's text) branch `id`'s
    /// conclusion.
    pub async fn set_conclusion(&self, id: &str, uuid: &str) -> ApiResult<()> {
        let t = self
            .thread(id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        check_branch(&t)?;
        let view = self
            .read_view(&t)
            .await
            .map_err(|e| ApiError::new(ErrorCode::Backend, format!("{e:#}")))?;
        let m = view
            .iter()
            .find(|m| m.uuid == uuid)
            .ok_or_else(|| ApiError::not_found("message"))?;
        if m.role != Role::Assistant || m.kind != MessageKind::Text {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "only one of the agent's replies can be the conclusion",
            ));
        }
        let (uuid, text) = reply_of(&view, m.turn)
            .ok_or_else(|| ApiError::new(ErrorCode::BadRequest, "that reply has no text"))?;
        let stale = view
            .iter()
            .any(|u| u.role == Role::User && u.kind == MessageKind::Text && u.turn > m.turn);
        self.amend(id, |t| {
            t.concluding = None;
            t.conclusion = Some(proto::Conclusion {
                message_uuid: uuid,
                text,
                at: now_ms(),
                stale,
            });
        });
        self.release_parent(id);
        Ok(())
    }
}
