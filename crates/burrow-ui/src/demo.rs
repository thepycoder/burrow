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
        todo: false,
        queued: Vec::new(),
        tasks: Vec::new(),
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
        input: serde_json::json!({"command": "grep -rn burrow_tree src\nrm -rf target/tmp"}),
        summary: "Bash: grep -rn burrow_tree src".into(),
        detail: Some("grep -rn burrow_tree src\nrm -rf target/tmp".into()),
        is_question: false,
        context: burrow_protocol::PermissionContext {
            intention: Some("Find the tree tool's uses, then clear the scratch folder".into()),
            reason: None,
            review: Some(burrow_protocol::PermissionReview {
                approve: false,
                rationale: "Recursive removal goes beyond the read-only search that was asked for."
                    .into(),
                model: Some("gpt-6-luna".into()),
            }),
        },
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

/// A subagent's trace (see `demo-trace`): its prompt, thinking, a tool
/// call with its result, and its report.
pub fn trace_messages() -> Vec<Message> {
    let msg = |uuid: &str, role: Role, kind: MessageKind, md: &str| Message {
        uuid: uuid.into(),
        role,
        kind,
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
    let tool = |id: &str| MessageKind::ToolUse {
        tool_use_id: id.into(),
        name: "Bash".into(),
    };
    let result = |id: &str| MessageKind::ToolResult {
        tool_use_id: id.into(),
        is_error: false,
    };
    vec![
        msg(
            "t-prompt",
            Role::User,
            MessageKind::Text,
            "Map the storage layer: where sessions are written, and what happens on a torn write. Report in under 200 words.",
        ),
        msg(
            "t-think1",
            Role::Assistant,
            MessageKind::Thinking,
            "I'll start from the store module, then follow the append path to see how a half-written line is read back.",
        ),
        msg(
            "t-tool1",
            Role::Assistant,
            tool("k1"),
            "Bash: rg -n \"fn append\" crates/burrowd/src",
        ),
        msg(
            "t-res1",
            Role::User,
            result("k1"),
            "crates/burrowd/src/store.rs:212: pub fn append(&self, rec: &Record) -> Result<()>",
        ),
        msg(
            "t-think2",
            Role::Assistant,
            MessageKind::Thinking,
            "append writes the record and the newline in one call, so a torn write leaves a line without its newline. The reader has to skip it rather than stop.",
        ),
        msg(
            "t-tool2",
            Role::Assistant,
            tool("k2"),
            "Bash: sed -n 180,240p crates/burrowd/src/store.rs",
        ),
        msg(
            "t-res2",
            Role::User,
            result("k2"),
            "let Some(end) = buf.iter().position(|&b| b == b'\\n') else { return Ok(None) };",
        ),
        msg(
            "t-report",
            Role::Assistant,
            MessageKind::Text,
            "Sessions are appended in `store.rs:212`, one JSON record per line. A torn write leaves a final line without its newline; the reader buffers until `\\n` and skips a last line that doesn't parse, so nothing after it is lost.",
        ),
    ]
}

/// The orange branch's conversation (see `demo-split`).
pub fn branch_messages() -> Vec<Message> {
    let mut msgs = messages();
    msgs[0].uuid = "b-prompt".into();
    msgs[0].markdown = "How would a torn write happen here?".into();
    msgs[0].is_fork_prompt = true;
    msgs[1].uuid = "b-reply".into();
    msgs[1].markdown = "A torn write happens when the CLI is killed mid-append: the last line of the JSONL file ends without a newline, and the next read sees half a record.\n\n- `serde_json` fails on that line and the parser stops, so every later record is lost.\n- A restart appends after the fragment, which glues two records together.\n\nThe fix is small: buffer until `\\n`, and skip (but log) a final line that doesn't parse.\n\n```rust\nlet Some(end) = buf.iter().position(|&b| b == b'\\n') else { return Ok(None) };\n```".into();
    msgs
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

/// Background tasks for the demo thread (see `demo-tasks`): a workflow in
/// its second phase and a command running, an agent done, one failed.
pub fn tasks(now: i64) -> Vec<burrow_protocol::BackgroundTask> {
    use burrow_protocol::{AgentState, BackgroundTask, TaskAgent, TaskKind, TaskPhase, TaskStatus};
    let task = |id: &str, kind, name: &str, status, ago: i64, took: Option<i64>| BackgroundTask {
        id: id.into(),
        kind,
        name: name.into(),
        agent_type: None,
        workflow: None,
        status,
        started_at: now - ago,
        ended_at: took.map(|t| now - ago + t),
        summary: None,
        last_tool: None,
        tool_uses: 0,
        phases: Vec::new(),
        agents: Vec::new(),
    };
    let phase = |title: &str, done, total, running| TaskPhase {
        title: title.into(),
        done,
        total,
        failed: 0,
        running,
    };
    let mut flow = task(
        "w1",
        TaskKind::Workflow,
        "Review the storage change",
        TaskStatus::Running,
        245_000,
        None,
    );
    flow.workflow = Some("review-changes".into());
    flow.summary = Some("Verify: verify:parser".into());
    flow.phases = vec![
        phase("Review", 3, 3, 0),
        phase("Verify", 1, 3, 2),
        phase("Report", 0, 0, 0),
    ];
    flow.agents = vec![
        TaskAgent {
            label: "verify:parser".into(),
            phase: Some("Verify".into()),
            state: AgentState::Running,
            activity: Some("Grep torn writes".into()),
        },
        TaskAgent {
            label: "verify:fork".into(),
            phase: Some("Verify".into()),
            state: AgentState::Running,
            activity: Some("Read src/fork.rs".into()),
        },
    ];
    let mut bash = task(
        "b1",
        TaskKind::Bash,
        "Run the integration tests",
        TaskStatus::Running,
        62_000,
        None,
    );
    bash.summary = None;
    let mut agent = task(
        "a1",
        TaskKind::Agent,
        "Find every caller of fork_point",
        TaskStatus::Completed,
        600_000,
        Some(48_000),
    );
    agent.agent_type = Some("Explore".into());
    agent.summary =
        Some("Three callers: the daemon's fork and checkpoint, and the MCP tool.".into());
    agent.tool_uses = 9;
    let mut failed = task(
        "b0",
        TaskKind::Bash,
        "cargo build --release",
        TaskStatus::Failed,
        900_000,
        Some(31_000),
    );
    failed.summary =
        Some("Background command \"cargo build --release\" failed (exit code 101)".into());
    vec![failed, agent, flow, bash]
}
