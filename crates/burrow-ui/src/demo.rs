//! Canned content for headless scenes and tests (`--scene demo`): one tree
//! whose reply carries a highlight in every state of SPEC §6.3.

use burrow_protocol::*;

use crate::State;

pub const REPLY: &str = "## Main aspects\n\nThe PR moves session storage to **SQLite** and adds a fork command. Three things stand out:\n\n- The parser assumes one record per line and breaks on torn writes.\n- Fork points are computed at click time, which is correct but untested for running turns.\n- The new `burrow_tree` tool is read-only, as it should be.\n\n```rust\nfn fork_point(chain: &[Record], at: usize) -> Option<Uuid> {\n    chain[at..].iter().rev().find(|r| r.indexable()).map(|r| r.uuid)\n}\n```\n\n| Area | Risk |\n|---|---|\n| storage | medium |\n| forking | low |\n\nOverall the change is sound; the parser deserves a second look.";

fn thread(
    id: &str,
    parent: Option<&str>,
    state: ThreadState,
    color: Option<&str>,
    unread: bool,
) -> Thread {
    Thread {
        id: id.into(),
        backend: "claude".into(),
        session_id: format!("session-{id}"),
        cwd: "/home/me/project".into(),
        tree_id: "root".into(),
        parent_id: parent.map(Into::into),
        title: Some(if parent.is_none() {
            "Review this PR, give me the main aspects".into()
        } else {
            id.into()
        }),
        color: color.map(Into::into),
        state,
        unread,
        model: None,
        effort: None,
        permission_mode: Some("auto".into()),
        imported: false,
        created_at: 0,
        updated_at: 0,
        anchor: None,
        question: None,
        last_answer_line: None,
        pending: None,
        error: None,
        ultracode: false,
        archived: false,
        queued: Vec::new(),
    }
}

fn anchored(mut t: Thread, quote: &str, question: &str) -> Thread {
    let start = REPLY.find(quote).expect("demo quote in reply");
    t.anchor = Some(Anchor {
        parent_id: "root".into(),
        message_uuid: "m-reply".into(),
        fork_at_uuid: Some("m-reply".into()),
        start,
        end: start + quote.len(),
        quote: quote.into(),
        prefix: String::new(),
        suffix: String::new(),
        checkpoint: false,
    });
    t.question = Some(question.into());
    t
}

pub fn threads() -> Vec<Thread> {
    let mut root = thread("root", None, ThreadState::Idle, Some("blue"), false);
    root.last_answer_line = Some("Main aspects".into());
    let mut done_unread = anchored(
        thread(
            "c-done",
            Some("root"),
            ThreadState::Idle,
            Some("orange"),
            true,
        ),
        "breaks on torn writes",
        "How would a torn write happen here?",
    );
    done_unread.last_answer_line =
        Some("A torn write happens when the CLI is killed mid-append.".into());
    let done_read = anchored(
        thread(
            "c-read",
            Some("root"),
            ThreadState::Idle,
            Some("green"),
            false,
        ),
        "SQLite",
        "Why SQLite and not a JSON file?",
    );
    let running = anchored(
        thread("c-running", Some("root"), ThreadState::Running, None, false),
        "computed at click time",
        "What happens if the parent is still streaming?",
    );
    let mut needs = anchored(
        thread(
            "c-needs",
            Some("root"),
            ThreadState::NeedsInput,
            None,
            false,
        ),
        "read-only",
        "Can it ever write?",
    );
    needs.pending = Some(PermissionRequest {
        id: "perm-1".into(),
        tool: "Bash".into(),
        input: serde_json::json!({"command": "grep -rn burrow_tree src"}),
        summary: "Bash: grep -rn burrow_tree src".into(),
        is_question: false,
    });
    let mut err = anchored(
        thread("c-error", Some("root"), ThreadState::Error, None, true),
        "deserves a second look",
        "What exactly?",
    );
    err.error = Some("claude exited unexpectedly (code Some(1))".into());
    // Checkpoint branches: forked from the end of the reply, no highlight.
    let checkpoint = |mut t: Thread, question: &str| {
        t.anchor = Some(Anchor {
            parent_id: "root".into(),
            message_uuid: "m-reply".into(),
            fork_at_uuid: Some("m-reply".into()),
            start: 0,
            end: 0,
            quote: String::new(),
            prefix: String::new(),
            suffix: String::new(),
            checkpoint: true,
        });
        t.question = Some(question.into());
        t.created_at = 1;
        t
    };
    let mut cp_done = checkpoint(
        thread(
            "c-cp-done",
            Some("root"),
            ThreadState::Idle,
            Some("purple"),
            true,
        ),
        "Now write the migration plan",
    );
    cp_done.last_answer_line = Some("Step 1: add the column with a default.".into());
    let cp_running = checkpoint(
        thread("c-cp-run", Some("root"), ThreadState::Running, None, false),
        "Draft the reply to the author",
    );
    vec![
        root,
        done_unread,
        done_read,
        running,
        needs,
        err,
        cp_done,
        cp_running,
    ]
}

pub fn messages() -> Vec<Message> {
    let msg = |uuid: &str, role: Role, md: &str| Message {
        uuid: uuid.into(),
        role,
        kind: MessageKind::Text,
        markdown: md.into(),
        turn: 0,
        api_id: None,
        block_index: None,
        unanchorable: None,
        timestamp: None,
        is_fork_prompt: false,
        html: None,
        images: Vec::new(),
    };
    vec![
        msg(
            "m-prompt",
            Role::User,
            "Review this PR, give me the main aspects",
        ),
        msg("m-reply", Role::Assistant, REPLY),
    ]
}

/// Loads the demo tree and focuses the root.
pub fn load(s: &mut State) {
    let snapshot = ServerEvent::Snapshot {
        protocol: PROTOCOL_VERSION,
        threads: threads(),
        active: vec![],
        settings: settings::defaults()
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
        features: vec![
            burrow_protocol::features::UPLOAD.into(),
            burrow_protocol::features::DICTATION.into(),
        ],
    };
    s.model.apply_event(&snapshot);
    s.model.apply_event(&ServerEvent::Transcript {
        thread: "root".into(),
        messages: messages(),
    });
    s.nav.focus = Some("root".into());
    s.opened = vec!["root".into()];
    s.status = String::new();
}
