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
        title_source: Default::default(),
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
        visited_at: 0,
        topic: None,
        topic_set: false,
        queued: Vec::new(),
        marked: false,
        main_branch: None,
        conclusion: None,
        concluding: None,
        conclusion_sent: None,
        waiting: None,
        steerable: false,
        tasks: Vec::new(),
        workspace: None,
        plan: Vec::new(),
        context: None,
        efforts: Vec::new(),
        work: false,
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
        handover: false,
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
            handover: false,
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
    // A level down: what waits there shows on the way to it (SPEC §6.7).
    let deep = |id: &str, parent: &str, state, color: Option<&str>, unread, question: &str| {
        let mut t = thread(id, Some(parent), state, color, unread);
        t.anchor = Some(Anchor {
            parent_id: parent.into(),
            message_uuid: format!("{parent}-reply"),
            fork_at_uuid: None,
            start: 0,
            end: 4,
            quote: "deep".into(),
            prefix: String::new(),
            suffix: String::new(),
            checkpoint: false,
            handover: false,
        });
        t.question = Some(question.into());
        t
    };
    let read_deep = deep(
        "c-read-deep",
        "c-read",
        ThreadState::Idle,
        Some("yellow"),
        true,
        "And with WAL mode?",
    );
    let cp_deep = deep(
        "c-cp-deep",
        "c-cp-done",
        ThreadState::NeedsInput,
        None,
        false,
        "Which table first?",
    );
    vec![
        read_deep,
        cp_deep,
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
        questions: Vec::new(),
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
        note: None,
        html: None,
        images: Vec::new(),
    };
    let mut prompt = msg(
        "m-prompt",
        Role::User,
        "Review this PR, give me the main aspects",
    );
    // 2026-12-01 09:41 UTC, for the time under the prompt.
    prompt.timestamp = Some(1_796_118_060_000);
    vec![prompt, msg("m-reply", Role::Assistant, REPLY)]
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
        note: None,
        html: None,
        images: Vec::new(),
        questions: Vec::new(),
    };
    let tool = |id: &str| MessageKind::ToolUse {
        tool_use_id: id.into(),
        name: "Bash".into(),
        detail: None,
        files: Vec::new(),
        line: None,
    };
    let result = |id: &str| MessageKind::ToolResult {
        tool_use_id: id.into(),
        is_error: false,
        line: None,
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
            burrow_protocol::features::LINKED_IMAGES.into(),
        ],
        topics: vec![],
        statuses: vec![],
        agent_models: vec![],
        usage: Vec::new(),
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

/// Topics around the demo tree: one busy, one mixed, one empty, one quiet,
/// with loose and imported sessions (see `demo-overview`).
pub fn load_topics(s: &mut State) {
    let now = rune::time::system_now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    const HOUR: i64 = 3_600_000;
    let topic = |id: &str, name: &str| Topic {
        id: id.into(),
        name: name.into(),
        created_at: now - 900 * HOUR,
        named_by: None,
        work: false,
    };
    s.model.apply_event(&ServerEvent::Topics {
        topics: vec![
            topic("storage", "Session storage"),
            topic("voice", "Voice bot"),
            topic("garden", "Garden plan"),
            topic("taxes", "Taxes"),
            topic("heating", "Heat pump"),
            topic("wiki", "Team wiki"),
            Topic {
                created_at: now,
                ..topic("empty", "Holiday")
            },
        ],
    });
    let mut put = |t: Thread| {
        s.model
            .apply_event(&ServerEvent::ThreadUpdated { thread: t });
    };
    for mut t in threads() {
        t.updated_at = now - 2 * HOUR;
        if t.id == "root" {
            t.topic = Some("storage".into());
        }
        put(t);
    }
    for (id, title, topic, backend, hours, color, line) in [
        (
            "v1",
            "Enclosure For The Pi Zero",
            Some("voice"),
            "claude",
            3,
            "green",
            "The lid needs 2 mm more clearance.",
        ),
        (
            "v2",
            "Wake Word Latency",
            Some("voice"),
            "antigravity",
            20,
            "purple",
            "Detection takes 240 ms on the satellite.",
        ),
        (
            "v3",
            "Microphone Range Test",
            Some("voice"),
            "copilot",
            50,
            "teal",
            "Reliable up to four metres.",
        ),
        (
            "v4",
            "Speaker Choice",
            Some("voice"),
            "claude",
            80,
            "pink",
            "The 4 ohm driver fits.",
        ),
        (
            "g1",
            "Planting Calendar",
            Some("garden"),
            "claude",
            30,
            "yellow",
            "Sow the beans in May.",
        ),
        (
            "x1",
            "Deductions For 2025",
            Some("taxes"),
            "claude",
            700,
            "blue",
            "Three receipts are missing.",
        ),
        (
            "h1",
            "Comparing Three Quotes",
            Some("heating"),
            "claude",
            120,
            "red",
            "The second one leaves out the buffer tank.",
        ),
        (
            "k1",
            "Page Tree Clean-up",
            Some("wiki"),
            "codex",
            200,
            "teal",
            "Forty pages have no owner.",
        ),
        (
            "l1",
            "USB Cable Search",
            None,
            "claude",
            6,
            "orange",
            "The short braided one is in stock.",
        ),
    ] {
        let mut t = thread(id, None, ThreadState::Idle, Some(color), id == "v1");
        t.tree_id = id.into();
        t.title = Some(title.into());
        t.title_source = TitleSource::Generated;
        t.topic = topic.map(Into::into);
        t.backend = backend.into();
        t.updated_at = now - hours * HOUR;
        t.last_answer_line = Some(line.into());
        put(t);
    }
    let mut t = thread("i1", None, ThreadState::Idle, None, false);
    t.tree_id = "i1".into();
    t.title = Some("From another app".into());
    t.imported = true;
    put(t);
    let status = |topic: &str, left_out, lines: &[(&str, &str)]| {
        let line = |l: &(&str, &str)| StatusLine {
            text: l.0.into(),
            thread: l.1.into(),
        };
        TopicStatus {
            topic: topic.into(),
            lines: lines.iter().map(line).collect(),
            by: "claude".into(),
            written_at: now - HOUR,
            left_out,
        }
    };
    s.model.apply_event(&ServerEvent::TopicStatuses {
        statuses: vec![
            status(
                "storage",
                0,
                &[
                    (
                        "Review found torn writes in the journal; one blocking bug left",
                        "root",
                    ),
                    ("The migration plan waits for your answer", "root"),
                    ("Next: reproduce the torn write in a test", "root"),
                ],
            ),
            status(
                "voice",
                1,
                &[(
                    "Lid redrawn with 2 mm more clearance; print it in olive PETG",
                    "v1",
                )],
            ),
            status(
                "heating",
                0,
                &[("Second quote is cheapest but lacks the buffer tank", "h1")],
            ),
            status("garden", 0, &[("Done: planting calendar made", "g1")]),
        ],
        writing: vec!["garden".into()],
    });
}

/// The demo thread's plan (see `demo-plan`): two steps done, one running
/// (with its running form), two to come.
pub fn plan() -> Vec<PlanStep> {
    let step = |text: &str, status, active: Option<&str>| PlanStep {
        text: text.into(),
        status,
        active: active.map(str::to_string),
    };
    vec![
        step("Read the heat pump's manual", PlanStatus::Completed, None),
        step("Compare the three quotes", PlanStatus::Completed, None),
        step(
            "Work out the buffer tank size",
            PlanStatus::InProgress,
            Some("Working out the buffer tank size"),
        ),
        step("Check the subsidy rules", PlanStatus::Pending, None),
        step("Write the recommendation", PlanStatus::Pending, None),
    ]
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

/// OpenCode with a few providers' models, as its daemon would send them:
/// GitHub Copilot's and OpenAI's, and a long OpenRouter list.
pub fn load_opencode(s: &mut State) {
    use burrow_protocol::{AgentModel, AgentModels};
    let m = |id: &str, name: &str, provider: &str| AgentModel {
        id: id.into(),
        name: name.into(),
        provider: provider.into(),
        efforts: Vec::new(),
        default: false,
    };
    let mut models = vec![
        m(
            "github-copilot/claude-opus-5.5",
            "Claude Opus 5.5",
            "GitHub Copilot",
        ),
        m(
            "github-copilot/claude-sonnet-5.5",
            "Claude Sonnet 5.5",
            "GitHub Copilot",
        ),
        m(
            "github-copilot/gpt-6.3-astra",
            "GPT-6.3 Astra",
            "GitHub Copilot",
        ),
        m("openai/gpt-6.2-sol", "GPT-6.2 Sol", "OpenAI"),
        m("openai/gpt-6-luna", "GPT-6 Luna", "OpenAI"),
        m("opencode/big-pickle", "Big Pickle", "OpenCode"),
    ];
    let makers = [
        (
            "anthropic",
            "Anthropic",
            ["claude-opus-5", "claude-sonnet-5", "claude-haiku-5"],
        ),
        (
            "openai",
            "OpenAI",
            ["gpt-6-sol", "gpt-6-luna", "gpt-6.1-terra"],
        ),
        (
            "google",
            "Google",
            ["gemini-4-neon", "gemini-4-carbon", "gemini-3.8-flash"],
        ),
        (
            "deepseek",
            "DeepSeek",
            ["deepseek-v4-pro", "deepseek-v4.1-flash", "deepseek-r3"],
        ),
        (
            "mistralai",
            "Mistral",
            ["mistral-large-3", "devstral-2", "codestral-3"],
        ),
        ("qwen", "Qwen", ["qwen4-coder", "qwen4-max", "qwen4-plus"]),
    ];
    for (slug, maker, names) in makers {
        for n in names {
            for variant in ["", ":free", "-preview"] {
                models.push(m(
                    &format!("openrouter/{slug}/{n}{variant}"),
                    &format!("{maker}: {n}{variant}"),
                    "OpenRouter",
                ));
            }
        }
    }
    s.model
        .features
        .push(burrow_protocol::features::OPENCODE.into());
    s.model.apply_event(&ServerEvent::AgentModels {
        list: AgentModels {
            backend: burrow_protocol::backends::OPENCODE.into(),
            models,
        },
    });
}
