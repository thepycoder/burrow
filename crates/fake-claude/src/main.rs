//! fake-claude: a stand-in for `claude -p --input-format stream-json
//! --output-format stream-json` (SPEC §9). Selected with `BURROW_CLAUDE_BIN`.
//!
//! Mirrors behaviour verified on Claude Code 2.1.333 against a mock API
//! (see M0-CHECKLIST.md):
//! * `system/init` at the start of every turn; `assistant` is emitted when a
//!   block completes (before `content_block_stop`); `result` ends the turn.
//! * Session JSONL at `$CLAUDE_CONFIG_DIR/projects/<cwd-slug>/<id>.jsonl`, one
//!   record per content block, with attachments interleaved on the chain.
//! * `--resume P --fork-session --resume-session-at U [--session-id N]`
//!   copies P's chain up to and including U, uuids preserved, sessionId
//!   rewritten; the new prompt's parent is U.
//! * API message, request and tool use ids are never reused, also not by a
//!   later process resuming the session: each holds a random per-process
//!   tag and a counter (`msg_fake<session>_<tag>_<n>`).
//! * Interrupt: partial assistant record + `[Request interrupted by user]`
//!   user record; `result` = error_during_execution; the process stays alive.
//! * `--permission-prompt-tool stdio`: `control_request` `can_use_tool`.
//! * A user message that arrives mid-turn joins the turn at its next step
//!   (after a tool's result), as on 2.1.353: written as a `queued_command`
//!   attachment, which the "model" then sees; nothing on stdout. One that
//!   arrives during the final reply gets a turn of its own after it.
//! * `--no-session-persistence`: nothing is written.
//! * `--settings <json-or-path>` (honours `ultracode`), repeatable `--add-dir`.
//! * `$CLAUDE_CONFIG_DIR/settings.json`: its `model` without `--model`, its
//!   `ultracode` unless `--settings` sets it.
//! * Live control requests, as verified on 2.1.331: `set_model` (later
//!   `system/init` events report the new model; answers `{"model": ...}`;
//!   null picks the default, not the settings' `model`),
//!   `apply_flag_settings` (`effortLevel`, `ultracode`; a null resets; no
//!   answer body) and `get_settings` (`response.applied`); on 2.1.335
//!   `set_permission_mode` (answers `{"mode": ...}`; `bypassPermissions`
//!   is refused unless launched in it; later `system/init` events report
//!   the new mode).
//! * `rewind_conversation` (verified on 2.1.331): drops the chain from the
//!   target prompt on, so the next prompt is parented where it was, in the
//!   same session; the old records stay in the file. Writes a `last-prompt`
//!   record with `explicit: true`. Refused (a success with `rewound: false`)
//!   mid-turn, for an unknown target, and when a later prompt is past
//!   `last_seen_user_message_uuid` (or there is any, without it).
//! * `stop_task` (verified on 2.1.353): the task is `killed`
//!   (`task_updated`), then `task_notification` `stopped`; an unknown or
//!   finished task is refused.
//!
//! Prompt directives (anywhere in the prompt):
//!   [[slow]]          stream a long reply slowly (interrupt tests)
//!   [[tool:CMD]]      call Bash with CMD (asks permission unless the mode never prompts)
//!   [[question]]      call AskUserQuestion (always asks)
//!   [[todo]]          call TodoWrite with a three-step list, the first done
//!                     and the second in progress (never asks)
//!   [[tools:A|B|…]]   call Bash once per command in one message, asking
//!                     every permission at once (as parallel subagents do)
//!                     before waiting for the answers, in any order
//!   [[thinking]]      emit a thinking block first
//!   [[long]]          reply with long Markdown (paragraphs, list, code, table)
//!   [[reply:TEXT]]    reply with exactly TEXT (to the end of the line)
//!   [[error]]         end the turn with an API error
//!   [[crash]]         exit(3) in the middle of streaming
//!   [[settings]]      reply with the process's current options and launch
//!                     marker: `model=M effort=E ultracode=B mode=P add_dirs=A,B pid=P`
//!                     (proves a live change reached the same process)
//!   [[leave-plan]]    leave plan mode for `default`, as an approved plan
//!                     does (the next turn's init reports it)
//!   [[background:MS]] start a background command and a workflow (the
//!                     `system/task_*` events of 2.1.331), end the turn,
//!                     then MS ms later end both and report in a turn of
//!                     its own (a new `init`, a `<task-notification>`
//!                     prompt), as the real CLI does. On stdin EOF the
//!                     process waits for them before exiting.
//! Default reply: `Fake reply N. I see K user texts: [a | b | ...]` — what
//! the "model" saw, so tests can check fork/resume context.
//!
//! Env: CLAUDE_CONFIG_DIR, FAKE_CLAUDE_LOG (append argv as JSON lines),
//! FAKE_CLAUDE_DELAY_MS (per streamed chunk, default 2), FAKE_CLAUDE_LOGGED_OUT=1,
//! FAKE_CLAUDE_REFUSE_CONTROL=1 (answer `set_model`, `apply_flag_settings`
//! and `set_permission_mode` with an error, like a CLI without them).

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const VERSION: &str = "2.1.999 (Claude Code fake)";
/// The model reported without `--model` and without a `model` in the
/// user's settings, and after `set_model` to null (which, like the real
/// CLI's, ignores those settings).
const DEFAULT_MODEL: &str = "claude-opus-5-5";
/// The context window a result names for any model (`modelUsage`).
const FAKE_CONTEXT_WINDOW: u64 = 200_000;

const VALUE_FLAGS: &[&str] = &[
    "--input-format",
    "--output-format",
    "--permission-mode",
    "--permission-prompt-tool",
    "--resume",
    "-r",
    "--resume-session-at",
    "--session-id",
    "--model",
    "--effort",
    "--mcp-config",
    "--settings",
    "--add-dir",
];
const BOOL_FLAGS: &[&str] = &[
    "-p",
    "--print",
    "--verbose",
    "--include-partial-messages",
    "--fork-session",
    "--no-session-persistence",
];

#[derive(Default, Debug)]
struct Args {
    print: bool,
    input_stream: bool,
    output_stream: bool,
    partial: bool,
    permission_mode: Option<String>,
    prompt_tool: Option<String>,
    resume: Option<String>,
    resume_at: Option<String>,
    fork: bool,
    session_id: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    /// `--settings`, as given (JSON or a file path).
    settings: Option<String>,
    no_persist: bool,
    mcp_configs: Vec<String>,
    add_dirs: Vec<String>,
}

fn help() -> String {
    let mut s = String::from(
        "Usage: claude [options] [command] [prompt]\n\nfake-claude test double.\n\nOptions:\n",
    );
    for f in BOOL_FLAGS.iter().chain(VALUE_FLAGS) {
        s.push_str(&format!("  {f}\n"));
    }
    s
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut i = 0;
    while i < argv.len() {
        let f = argv[i].as_str();
        if VALUE_FLAGS.contains(&f) {
            let v = argv
                .get(i + 1)
                .cloned()
                .ok_or_else(|| format!("error: option '{f}' argument missing"))?;
            match f {
                "--input-format" => a.input_stream = v == "stream-json",
                "--output-format" => a.output_stream = v == "stream-json",
                "--permission-mode" => a.permission_mode = Some(v),
                "--permission-prompt-tool" => a.prompt_tool = Some(v),
                "--resume" | "-r" => a.resume = Some(v),
                "--resume-session-at" => a.resume_at = Some(v),
                "--session-id" => a.session_id = Some(v),
                "--model" => a.model = Some(v),
                "--effort" => a.effort = Some(v),
                "--settings" => a.settings = Some(v),
                "--mcp-config" => a.mcp_configs.push(v),
                "--add-dir" => a.add_dirs.push(v),
                _ => {}
            }
            i += 2;
        } else if BOOL_FLAGS.contains(&f) {
            match f {
                "-p" | "--print" => a.print = true,
                "--include-partial-messages" => a.partial = true,
                "--fork-session" => a.fork = true,
                "--no-session-persistence" => a.no_persist = true,
                _ => {}
            }
            i += 1;
        } else {
            return Err(format!("error: unknown option '{f}'"));
        }
    }
    Ok(a)
}

/// `--settings` takes a JSON string or the path of a JSON file.
fn load_settings(raw: &str) -> Result<Value, String> {
    let text = if raw.trim_start().starts_with('{') {
        raw.to_string()
    } else {
        std::fs::read_to_string(raw)
            .map_err(|e| format!("error: cannot read settings file {raw}: {e}"))?
    };
    serde_json::from_str(&text).map_err(|e| format!("error: invalid settings JSON: {e}"))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn slug(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude"))
}

fn projects_dir() -> PathBuf {
    config_dir().join("projects")
}

/// The user's `settings.json`, which the real CLI layers under `--model`
/// and `--settings`.
fn user_settings() -> Value {
    std::fs::read_to_string(config_dir().join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

fn find_session(id: &str) -> Option<PathBuf> {
    let name = format!("{id}.jsonl");
    std::fs::read_dir(projects_dir())
        .ok()?
        .flatten()
        .map(|d| d.path().join(&name))
        .find(|p| p.is_file())
}

fn delay() -> Duration {
    Duration::from_millis(
        std::env::var("FAKE_CLAUDE_DELAY_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2),
    )
}

struct Session {
    id: String,
    cwd: String,
    model: String,
    effort: Option<String>,
    ultracode: bool,
    mode: String,
    path: Option<PathBuf>,
    /// The conversation as the "model" sees it (chain records), for replies.
    chain: Vec<Value>,
    /// Records to write before the first new record (fork copy).
    pending_copy: Vec<Value>,
    last_uuid: Option<String>,
    /// API messages made by this process.
    msg_counter: u32,
    /// Random, one per process: part of every API message, request and tool
    /// id ([`Session::api_id`]).
    process_tag: String,
    args: Args,
    /// User messages that arrived mid-turn.
    queued: VecDeque<Value>,
    stdin: Receiver<Option<Value>>,
    eof: bool,
    /// A turn is running (control requests then arrive through
    /// `poll_control`).
    in_turn: bool,
    /// `[[background:MS]]` tasks: when each set ends, and its number.
    background: Vec<(Instant, u32)>,
    bg_counter: u32,
    /// Background tasks stopped with `stop_task`.
    stopped: std::collections::HashSet<String>,
}

impl Session {
    /// An id like the API's message (`msg`), request (`req`) and tool use
    /// (`toolu`) ids, for this process's `n`th API message. Unique across
    /// processes, as the real ones are: a resumed session runs in a new
    /// process and must not reuse an id an earlier turn wrote (a reused
    /// message id makes a client take a streamed block for one it already
    /// has). A random tag rather than the pid, which can come round again.
    fn api_id(&self, kind: &str, n: u32) -> String {
        let session: String = self.id.chars().take(8).collect();
        format!("{kind}_fake{session}_{}_{n}", self.process_tag)
    }

    fn out(&self, mut v: Value) {
        if let Value::Object(m) = &mut v {
            m.entry("session_id").or_insert(json!(self.id));
        }
        let mut so = std::io::stdout().lock();
        let _ = writeln!(so, "{v}");
        let _ = so.flush();
    }

    fn base_record(&self, rtype: &str) -> Value {
        json!({
            "parentUuid": self.last_uuid,
            "isSidechain": false,
            "userType": "external",
            "cwd": self.cwd,
            "sessionId": self.id,
            "version": "2.1.999",
            "gitBranch": "",
            "entrypoint": "sdk-cli",
            "type": rtype,
            "uuid": new_uuid(),
            "timestamp": now(),
        })
    }

    fn write(&mut self, rec: Value) -> Value {
        if let Some(u) = rec.get("uuid").and_then(Value::as_str) {
            self.last_uuid = Some(u.to_string());
        }
        self.chain.push(rec.clone());
        if let Some(p) = &self.path {
            let mut lines = String::new();
            for c in self.pending_copy.drain(..) {
                lines.push_str(&c.to_string());
                lines.push('\n');
            }
            lines.push_str(&rec.to_string());
            lines.push('\n');
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = f.write_all(lines.as_bytes());
            }
        }
        rec
    }

    fn write_attachment(&mut self, kind: &str) {
        let mut r = self.base_record("attachment");
        r["attachment"] = json!({ "type": kind });
        self.write(r);
    }

    /// Non-blocking poll of stdin during a turn. Returns true on interrupt.
    fn poll_control(&mut self) -> bool {
        loop {
            match self.stdin.try_recv() {
                Ok(Some(v)) => {
                    if self.handle_control(&v) {
                        return true;
                    }
                }
                Ok(None) => {
                    self.eof = true;
                    return false;
                }
                Err(_) => return false,
            }
        }
    }

    /// Returns true if `v` is an interrupt.
    fn handle_control(&mut self, v: &Value) -> bool {
        match v.get("type").and_then(Value::as_str) {
            Some("user") => {
                self.queued.push_back(v.clone());
                false
            }
            Some("control_request") => {
                let rid = v.get("request_id").cloned().unwrap_or(Value::Null);
                let req = v.get("request").unwrap_or(&Value::Null);
                if req.get("subtype").and_then(Value::as_str) == Some("interrupt") {
                    self.out(json!({"type": "control_response", "response": {"subtype": "success", "request_id": rid, "response": {"still_queued": []}}}));
                    return true;
                }
                let response = match self.control_answer(req) {
                    Ok(Value::Null) => json!({"subtype": "success", "request_id": rid}),
                    Ok(body) => json!({"subtype": "success", "request_id": rid, "response": body}),
                    Err(e) => json!({"subtype": "error", "request_id": rid, "error": e}),
                };
                self.out(json!({"type": "control_response", "response": response}));
                false
            }
            _ => false,
        }
    }

    /// Answers a control request other than an interrupt, like the real
    /// CLI. `Ok(Null)` is a success without a body.
    fn control_answer(&mut self, req: &Value) -> Result<Value, String> {
        let subtype = req.get("subtype").and_then(Value::as_str).unwrap_or("");
        let refuse = std::env::var_os("FAKE_CLAUDE_REFUSE_CONTROL").is_some();
        match subtype {
            "set_model" | "apply_flag_settings" | "set_permission_mode" if refuse => {
                Err(format!("Unsupported control request subtype: {subtype}"))
            }
            "set_model" => {
                let model = req.get("model").and_then(Value::as_str);
                self.model = model.unwrap_or(DEFAULT_MODEL).to_string();
                Ok(json!({ "model": model }))
            }
            "set_permission_mode" => {
                let mode = req.get("mode").and_then(Value::as_str).unwrap_or("");
                let launched_bypass =
                    self.args.permission_mode.as_deref() == Some("bypassPermissions");
                match mode {
                    "bypassPermissions" if !launched_bypass => Err(
                        "Cannot set permission mode to bypassPermissions because the session was not launched with --dangerously-skip-permissions".into(),
                    ),
                    "default" | "acceptEdits" | "auto" | "plan" | "dontAsk" | "bypassPermissions" => {
                        self.mode = mode.to_string();
                        Ok(json!({ "mode": mode }))
                    }
                    _ => Err(format!("Invalid permission mode: {mode}")),
                }
            }
            "apply_flag_settings" => {
                let settings = req.get("settings").unwrap_or(&Value::Null);
                if let Some(e) = settings.get("effortLevel") {
                    self.effort = e.as_str().map(str::to_string);
                }
                if let Some(u) = settings.get("ultracode") {
                    self.ultracode = u.as_bool().unwrap_or(false);
                }
                Ok(Value::Null)
            }
            // The SDK handshake: what the daemon's model probe reads.
            "initialize" => Ok(json!({"models": [
                {"value": "default", "resolvedModel": "claude-opus-5-6", "displayName": "Default (recommended)"},
                {"value": "opus", "resolvedModel": "claude-opus-5-6", "displayName": "Opus 5.6",
                 "supportedEffortLevels": ["low", "medium", "high"]},
                {"value": "claude-opus-5-5", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5", "overflow": true},
            ]})),
            "rewind_conversation" if refuse => {
                Err(format!("Unsupported control request subtype: {subtype}"))
            }
            "rewind_conversation" => Ok(self.rewind(req)),
            "stop_task" => {
                let id = req.get("task_id").and_then(Value::as_str).unwrap_or("");
                let live = self.background.iter().any(|(_, n)| {
                    [format!("bfake{n}"), format!("wfake{n}")].contains(&id.to_string())
                });
                if !live || !self.stopped.insert(id.to_string()) {
                    return Err(format!("No running task with id {id}"));
                }
                let end = chrono::Utc::now().timestamp_millis();
                self.out(json!({"type": "system", "subtype": "task_updated", "task_id": id, "patch": {"status": "killed", "end_time": end}, "uuid": new_uuid()}));
                self.out(json!({"type": "system", "subtype": "task_notification", "task_id": id, "status": "stopped", "summary": "Stopped", "uuid": new_uuid()}));
                Ok(json!({}))
            }
            "get_settings" => Ok(json!({ "applied": {
                "model": self.model, "effort": self.effort, "ultracode": self.ultracode,
                "ultracodeRequested": self.ultracode, "ultracodeAvailable": true,
            }})),
            _ => Ok(json!({})),
        }
    }

    /// `rewind_conversation`, as the real CLI answers it.
    fn rewind(&mut self, req: &Value) -> Value {
        let refuse = |reason: &str| {
            json!({
                "rewound": false, "prefillText": null, "precedingAssistantUuid": null,
                "error": reason.replace('_', " "), "reason": reason,
            })
        };
        if self.in_turn {
            return refuse("turn_running");
        }
        let uuid_of = |r: &Value| r.get("uuid").and_then(Value::as_str).map(str::to_string);
        let is_prompt = |r: &Value| {
            r.get("type").and_then(Value::as_str) == Some("user")
                && match r.pointer("/message/content") {
                    Some(Value::String(_)) => true,
                    Some(Value::Array(a)) => a
                        .iter()
                        .all(|b| b.get("type").and_then(Value::as_str) != Some("tool_result")),
                    _ => false,
                }
        };
        let target = req.get("target_message_uuid").and_then(Value::as_str);
        let Some(i) = self
            .chain
            .iter()
            .position(|r| is_prompt(r) && uuid_of(r).as_deref() == target)
        else {
            return refuse("target_not_found");
        };
        let seen = req
            .get("last_seen_user_message_uuid")
            .and_then(Value::as_str)
            .and_then(|u| {
                self.chain
                    .iter()
                    .position(|r| uuid_of(r).as_deref() == Some(u))
            });
        if self.chain[i + 1..].iter().any(is_prompt)
            && seen.is_none_or(|k| self.chain[k + 1..].iter().any(is_prompt))
        {
            return refuse(if seen.is_none() {
                "stale_target"
            } else {
                "unseen_later_turn"
            });
        }
        let prefill = match self.chain[i].pointer("/message/content") {
            Some(Value::String(t)) => t.clone(),
            _ => String::new(),
        };
        let preceding = self.chain[..i]
            .iter()
            .rev()
            .find(|r| r.get("type").and_then(Value::as_str) == Some("assistant"))
            .and_then(uuid_of);
        self.chain.truncate(i);
        self.last_uuid = self.chain.last().and_then(uuid_of);
        self.append(&json!({
            "type": "last-prompt", "lastPrompt": prefill, "leafUuid": preceding,
            "explicit": true, "sessionId": self.id,
        }));
        json!({
            "rewound": true, "targetMessageUuid": target, "prefillText": prefill,
            "precedingAssistantUuid": preceding,
        })
    }

    /// Appends a line that isn't on the chain (after a pending fork copy).
    fn append(&mut self, rec: &Value) {
        let Some(p) = &self.path else { return };
        let mut lines = String::new();
        for c in self.pending_copy.drain(..) {
            lines.push_str(&c.to_string());
            lines.push('\n');
        }
        lines.push_str(&rec.to_string());
        lines.push('\n');
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = f.write_all(lines.as_bytes());
        }
    }

    /// The `[[settings]]` reply: the options this process runs with now and
    /// its pid, so a test can tell a live change from a restart.
    fn settings_line(&self) -> String {
        let add_dirs = if self.args.add_dirs.is_empty() {
            "none".to_string()
        } else {
            self.args.add_dirs.join(",")
        };
        format!(
            "model={} effort={} ultracode={} mode={} add_dirs={add_dirs} pid={}",
            self.model,
            self.effort.as_deref().unwrap_or("none"),
            self.ultracode,
            self.mode,
            std::process::id()
        )
    }

    fn user_texts(&self) -> Vec<String> {
        let mut out = Vec::new();
        for r in &self.chain {
            if r.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command") {
                if let Some(Value::Array(a)) = r.pointer("/attachment/prompt") {
                    out.extend(
                        a.iter()
                            .filter_map(|b| b.get("text").and_then(Value::as_str))
                            .map(str::to_string),
                    );
                }
                continue;
            }
            if r.get("type").and_then(Value::as_str) != Some("user") {
                continue;
            }
            match r.pointer("/message/content") {
                Some(Value::String(s)) => out.push(s.clone()),
                Some(Value::Array(a)) => {
                    for b in a {
                        if b.get("type").and_then(Value::as_str) == Some("text") {
                            out.push(
                                b.get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        out.into_iter()
            .map(|t| {
                t.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(40)
                    .collect()
            })
            .collect()
    }

    fn mode_never_prompts(&self) -> bool {
        matches!(
            self.mode.as_str(),
            "auto" | "bypassPermissions" | "acceptEdits"
        )
    }

    /// Streams one content block and writes its record. Returns false if
    /// interrupted midway (the partial record is still written).
    fn stream_block(
        &mut self,
        api_id: &str,
        index: u32,
        block: Value,
        chunk_delay: Duration,
    ) -> bool {
        let btype = block["type"].as_str().unwrap_or("text").to_string();
        let (start_block, field, dtype) = match btype.as_str() {
            "thinking" => (
                json!({"type": "thinking", "thinking": ""}),
                "thinking",
                "thinking_delta",
            ),
            "tool_use" => (
                json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}),
                "",
                "",
            ),
            _ => (json!({"type": "text", "text": ""}), "text", "text_delta"),
        };
        if self.args.partial {
            self.out(json!({"type": "stream_event", "event": {"type": "content_block_start", "index": index, "content_block": start_block}, "parent_tool_use_id": null, "uuid": new_uuid()}));
        }
        let mut emitted = String::new();
        let mut interrupted = false;
        if !field.is_empty() {
            let full = block[field].as_str().unwrap_or("").to_string();
            let chars: Vec<char> = full.chars().collect();
            for chunk in chars.chunks(12) {
                let piece: String = chunk.iter().collect();
                if self.args.partial {
                    self.out(json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": index, "delta": {"type": dtype, field: piece}}, "parent_tool_use_id": null, "uuid": new_uuid()}));
                }
                emitted.push_str(&piece);
                std::thread::sleep(chunk_delay);
                if self.poll_control() {
                    interrupted = true;
                    break;
                }
            }
        } else if self.args.partial {
            self.out(json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": block["input"].to_string()}}, "parent_tool_use_id": null, "uuid": new_uuid()}));
        }
        let mut final_block = block.clone();
        if !field.is_empty() {
            final_block[field] = json!(emitted);
        }
        let mut rec = self.base_record("assistant");
        rec["message"] = json!({
            "id": api_id, "type": "message", "role": "assistant", "model": self.model,
            "content": [final_block], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 100, "output_tokens": 20, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
        });
        rec["requestId"] = json!(self.api_id("req", self.msg_counter));
        rec["apiBlockIndex"] = json!(index);
        let rec = self.write(rec);
        let mut ev = json!({"type": "assistant", "message": rec["message"], "parent_tool_use_id": null, "uuid": rec["uuid"], "timestamp": rec["timestamp"]});
        ev["session_id"] = json!(self.id);
        self.out(ev);
        if self.args.partial {
            self.out(json!({"type": "stream_event", "event": {"type": "content_block_stop", "index": index}, "parent_tool_use_id": null, "uuid": new_uuid()}));
        }
        !interrupted
    }

    fn api_message(&mut self, blocks: Vec<Value>, chunk_delay: Duration, crash: bool) -> bool {
        self.msg_counter += 1;
        let api_id = self.api_id("msg", self.msg_counter);
        if self.args.partial {
            self.out(json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": api_id, "type": "message", "role": "assistant", "model": self.model, "content": [], "usage": {"input_tokens": 100, "output_tokens": 1}}}, "parent_tool_use_id": null, "uuid": new_uuid()}));
        }
        for (i, b) in blocks.into_iter().enumerate() {
            if crash {
                if self.args.partial {
                    self.out(json!({"type": "stream_event", "event": {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}}, "parent_tool_use_id": null}));
                    self.out(json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": "partial "}}, "parent_tool_use_id": null}));
                }
                eprintln!("fake-claude: simulated crash");
                std::process::exit(3);
            }
            if !self.stream_block(&api_id, i as u32, b, chunk_delay) {
                return false;
            }
        }
        if self.args.partial {
            self.out(json!({"type": "stream_event", "event": {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 20}}, "parent_tool_use_id": null, "uuid": new_uuid()}));
            self.out(json!({"type": "stream_event", "event": {"type": "message_stop"}, "parent_tool_use_id": null, "uuid": new_uuid()}));
        }
        true
    }

    /// Waits for the answer to a can_use_tool request.
    /// Returns Some(allowed, updated_input) or None if interrupted / EOF.
    fn ask_permission(
        &mut self,
        tool: &str,
        input: &Value,
        tool_use_id: &str,
    ) -> Option<(bool, Value, String)> {
        self.ask_permissions(&[(tool.to_string(), input.clone(), tool_use_id.to_string())])
            .map(|mut a| a.remove(0))
    }

    /// Sends a can_use_tool request for each call, all at once, then waits
    /// for every answer (in whatever order they come). The answers are in
    /// the order of `calls`; None if interrupted / EOF.
    fn ask_permissions(
        &mut self,
        calls: &[(String, Value, String)],
    ) -> Option<Vec<(bool, Value, String)>> {
        let mut rids = Vec::new();
        for (tool, input, tool_use_id) in calls {
            let rid = new_uuid();
            self.out(json!({
                "type": "control_request", "request_id": rid,
                "request": {"subtype": "can_use_tool", "tool_name": tool, "display_name": tool, "input": input,
                            "tool_use_id": tool_use_id, "permission_suggestions": []}
            }));
            rids.push(rid);
        }
        let mut answers: Vec<Option<(bool, Value, String)>> = vec![None; calls.len()];
        while answers.iter().any(Option::is_none) {
            match self.stdin.recv() {
                Ok(Some(v)) => {
                    let answered = (v.get("type").and_then(Value::as_str)
                        == Some("control_response"))
                    .then(|| v.pointer("/response/request_id").and_then(Value::as_str))
                    .flatten()
                    .and_then(|r| rids.iter().position(|rid| rid == r));
                    if let Some(i) = answered {
                        let r = v
                            .pointer("/response/response")
                            .cloned()
                            .unwrap_or(Value::Null);
                        let allow = r.get("behavior").and_then(Value::as_str) == Some("allow");
                        let upd = r
                            .get("updatedInput")
                            .cloned()
                            .unwrap_or_else(|| calls[i].1.clone());
                        let msg = r
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("denied")
                            .to_string();
                        answers[i] = Some((allow, upd, msg));
                        continue;
                    }
                    if self.handle_control(&v) {
                        for (rid, a) in rids.iter().zip(&answers) {
                            if a.is_none() {
                                self.out(
                                    json!({"type": "control_cancel_request", "request_id": rid}),
                                );
                            }
                        }
                        return None;
                    }
                }
                Ok(None) | Err(_) => {
                    self.eof = true;
                    return None;
                }
            }
        }
        Some(answers.into_iter().map(Option::unwrap).collect())
    }

    /// Takes the user messages that arrived mid-turn into the turn, at a
    /// step boundary: a `queued_command` attachment each, as the real CLI
    /// writes them. False if an interrupt came meanwhile.
    fn take_in_queued(&mut self) -> bool {
        if self.poll_control() {
            return false;
        }
        while let Some(m) = self.queued.pop_front() {
            let prompt = match m.pointer("/message/content") {
                Some(Value::String(t)) => json!([{"type": "text", "text": t}]),
                Some(c) => c.clone(),
                None => json!([]),
            };
            let mut r = self.base_record("attachment");
            r["attachment"] =
                json!({"type": "queued_command", "prompt": prompt, "commandMode": "prompt"});
            self.write(r);
        }
        true
    }

    fn tool_result(&mut self, tool_use_id: &str, source_uuid: &str, content: &str, is_error: bool) {
        let mut r = self.base_record("user");
        r["parentUuid"] = json!(source_uuid);
        r["message"] = json!({"role": "user", "content": [{"tool_use_id": tool_use_id, "type": "tool_result", "content": content, "is_error": is_error}]});
        r["sourceToolAssistantUUID"] = json!(source_uuid);
        let r = self.write(r);
        self.out(json!({"type": "user", "message": r["message"], "parent_tool_use_id": null, "uuid": r["uuid"], "timestamp": r["timestamp"]}));
    }

    fn interrupted(&mut self) {
        let mut r = self.base_record("user");
        r["message"] = json!({"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]});
        let r = self.write(r);
        self.out(json!({"type": "user", "message": r["message"], "parent_tool_use_id": null, "uuid": r["uuid"]}));
        self.out(json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "terminal_reason": "aborted_streaming", "duration_ms": 1, "num_turns": 1, "total_cost_usd": 0.0, "uuid": new_uuid()}));
    }

    /// `[[background:MS]]`: a background command and a workflow with one
    /// phase of one agent, as 2.1.331 reports them.
    fn start_background(&mut self, ms: u64) {
        self.bg_counter += 1;
        let n = self.bg_counter;
        let (b, w) = (format!("bfake{n}"), format!("wfake{n}"));
        let sys = |subtype: &str, mut v: Value| {
            v["type"] = json!("system");
            v["subtype"] = json!(subtype);
            v["uuid"] = json!(new_uuid());
            v
        };
        self.out(sys(
            "background_tasks_changed",
            json!({"tasks": [
                {"task_id": b, "task_type": "local_bash", "description": "Fake background command"},
                {"task_id": w, "task_type": "local_workflow", "description": "A fake workflow"},
            ]}),
        ));
        self.out(sys(
            "task_started",
            json!({"task_id": b, "task_type": "local_bash", "is_backgrounded": true, "description": "Fake background command"}),
        ));
        self.out(sys(
            "task_started",
            json!({"task_id": w, "task_type": "local_workflow", "workflow_name": "fake-flow", "description": "A fake workflow"}),
        ));
        self.out(sys(
            "task_progress",
            json!({"task_id": w, "description": "Look: look:a", "last_tool_name": "look:a", "workflow_progress": workflow_rows("progress")}),
        ));
        self.background
            .push((Instant::now() + Duration::from_millis(ms), n));
    }

    /// Ends the background tasks that are due, each set reporting in a turn
    /// of its own. True if any did.
    fn finish_due_background(&mut self) -> bool {
        let now = Instant::now();
        let Some(i) = self.background.iter().position(|(at, _)| *at <= now) else {
            return false;
        };
        let (_, n) = self.background.remove(i);
        let (b, w) = (format!("bfake{n}"), format!("wfake{n}"));
        let end = chrono::Utc::now().timestamp_millis();
        let sys = |subtype: &str, mut v: Value| {
            v["type"] = json!("system");
            v["subtype"] = json!(subtype);
            v["uuid"] = json!(new_uuid());
            v
        };
        self.out(sys(
            "task_progress",
            json!({"task_id": w, "description": "Look: look:a", "workflow_progress": workflow_rows("done")}),
        ));
        for (id, summary) in [
            (
                &b,
                "Background command \"Fake background command\" completed (exit code 0)",
            ),
            (&w, "Dynamic workflow \"A fake workflow\" completed"),
        ] {
            if self.stopped.contains(id.as_str()) {
                continue;
            }
            self.out(sys(
                "task_updated",
                json!({"task_id": id, "patch": {"status": "completed", "end_time": end}}),
            ));
            self.out(sys(
                "task_notification",
                json!({"task_id": id, "status": "completed", "summary": summary}),
            ));
        }
        let left: Vec<Value> = self
            .background
            .iter()
            .flat_map(|(_, m)| {
                [
                    json!({"task_id": format!("bfake{m}"), "task_type": "local_bash", "description": "Fake background command"}),
                    json!({"task_id": format!("wfake{m}"), "task_type": "local_workflow", "description": "A fake workflow"}),
                ]
            })
            .collect();
        self.out(sys("background_tasks_changed", json!({"tasks": left})));
        // The turn the CLI starts by itself to report it.
        let note = format!(
            "<task-notification>\n<task-id>{b}</task-id>\n<status>completed</status>\n<summary>Background command \"Fake background command\" completed (exit code 0)</summary>\n</task-notification>"
        );
        let msg = json!({"type": "user", "message": {"role": "user", "content": note}});
        self.in_turn = true;
        self.run_turn(&msg);
        self.in_turn = false;
        true
    }

    fn run_turn(&mut self, msg: &Value) {
        // init at the start of every turn, like the real CLI.
        self.out(json!({
            "type": "system", "subtype": "init", "cwd": self.cwd, "model": self.model,
            "permissionMode": self.mode, "tools": ["Bash", "Read", "AskUserQuestion"],
            "mcp_servers": self.args.mcp_configs.iter().map(|c| json!({"name": "config", "source": c})).collect::<Vec<_>>(),
            "claude_code_version": "2.1.999", "uuid": new_uuid(),
        }));
        let content = msg
            .pointer("/message/content")
            .cloned()
            .unwrap_or(json!(""));
        let prompt = match &content {
            Value::String(s) => s.clone(),
            Value::Array(a) => a
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        let mut u = self.base_record("user");
        u["message"] = json!({"role": "user", "content": content});
        u["promptId"] = json!(new_uuid());
        self.write(u);
        self.write_attachment("skill_listing");

        let has = |d: &str| prompt.contains(d);
        let directive = |name: &str| -> Option<String> {
            let tag = format!("[[{name}:");
            let i = prompt.find(&tag)?;
            let rest = &prompt[i + tag.len()..];
            Some(rest[..rest.find("]]").unwrap_or(rest.len())].to_string())
        };
        if let Some(ms) = directive("background") {
            self.start_background(ms.trim().parse().unwrap_or(500));
        }
        let slow = has("[[slow]]");
        let chunk_delay = if slow {
            Duration::from_millis(40)
        } else {
            delay()
        };

        if has("[[error]]") {
            let mut r = self.base_record("assistant");
            r["isApiErrorMessage"] = json!(true);
            r["message"] = json!({"id": new_uuid(), "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": "API Error: 500 fake overload"}]});
            let r = self.write(r);
            self.out(json!({"type": "assistant", "message": r["message"], "parent_tool_use_id": null, "uuid": r["uuid"]}));
            self.out(json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "result": "API Error: 500 fake overload", "duration_ms": 1, "num_turns": 1, "total_cost_usd": 0.0}));
            return;
        }

        let mut blocks = Vec::new();
        if has("[[thinking]]") {
            blocks.push(json!({"type": "thinking", "thinking": "Let me think about this carefully.", "signature": "fake"}));
        }

        // Several Bash calls in one message, asked about all at once.
        if let Some(cmds) = directive("tools") {
            let calls: Vec<(String, Value, String)> = cmds
                .split('|')
                .enumerate()
                .map(|(i, cmd)| {
                    let id = format!("{}_{i}", self.api_id("toolu", self.msg_counter + 1));
                    let input = json!({"command": cmd.trim(), "description": "fake tool call"});
                    ("Bash".to_string(), input, id)
                })
                .collect();
            for (name, input, id) in &calls {
                blocks.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
            }
            if !self.api_message(std::mem::take(&mut blocks), chunk_delay, false) {
                return self.interrupted();
            }
            let source = self.last_uuid.clone().unwrap_or_default();
            let Some(answers) = self.ask_permissions(&calls) else {
                return self.interrupted();
            };
            for ((_, _, id), (allow, upd, msg)) in calls.iter().zip(answers) {
                if allow {
                    let out = format!("fake output of `{}`", upd["command"].as_str().unwrap_or(""));
                    self.tool_result(id, &source, &out, false);
                } else {
                    self.tool_result(id, &source, &msg, true);
                }
            }
            if !self.take_in_queued() {
                return self.interrupted();
            }
        }

        // Tool call (Bash or AskUserQuestion) before the final answer.
        let tool = if has("[[question]]") {
            Some((
                "AskUserQuestion".to_string(),
                json!({"questions": [{"question": "Which option?", "header": "Pick", "options": [{"label": "A", "description": "first"}, {"label": "B", "description": "second"}], "multiSelect": false}]}),
            ))
        } else if has("[[todo]]") {
            Some((
                "TodoWrite".to_string(),
                json!({"todos": [
                    {"content": "Read the code", "status": "completed", "activeForm": "Reading the code"},
                    {"content": "Fix the bug", "status": "in_progress", "activeForm": "Fixing the bug"},
                    {"content": "Run the tests", "status": "pending", "activeForm": "Running the tests"}]}),
            ))
        } else {
            directive("tool").map(|cmd| {
                (
                    "Bash".to_string(),
                    json!({"command": cmd, "description": "fake tool call"}),
                )
            })
        };
        if let Some((name, input)) = tool {
            let tool_use_id = self.api_id("toolu", self.msg_counter + 1);
            blocks
                .push(json!({"type": "tool_use", "id": tool_use_id, "name": name, "input": input}));
            if !self.api_message(std::mem::take(&mut blocks), chunk_delay, false) {
                return self.interrupted();
            }
            let source = self.last_uuid.clone().unwrap_or_default();
            let must_ask =
                name == "AskUserQuestion" || (name != "TodoWrite" && !self.mode_never_prompts());
            let outcome = if must_ask {
                if self.mode == "dontAsk" || self.args.prompt_tool.as_deref() != Some("stdio") {
                    Some((
                        false,
                        input.clone(),
                        "Permission to use this tool was denied (no prompt available)".to_string(),
                    ))
                } else {
                    self.ask_permission(&name, &input, &tool_use_id)
                }
            } else {
                Some((true, input.clone(), String::new()))
            };
            match outcome {
                None => return self.interrupted(),
                Some((true, upd, _)) => {
                    let out = if name == "TodoWrite" {
                        "Todos have been modified successfully.".to_string()
                    } else if name == "AskUserQuestion" {
                        format!(
                            "User answered: {}",
                            upd.get("answers")
                                .map(|a| a.to_string())
                                .unwrap_or_else(|| "(no answers)".into())
                        )
                    } else {
                        format!("fake output of `{}`", upd["command"].as_str().unwrap_or(""))
                    };
                    self.tool_result(&tool_use_id, &source, &out, false);
                }
                Some((false, _, msg)) => self.tool_result(&tool_use_id, &source, &msg, true),
            }
            self.write_attachment("todo_reminder");
            if !self.take_in_queued() {
                return self.interrupted();
            }
        }

        // An approved plan: the real CLI leaves plan mode by itself (to
        // `default`; verified on 2.1.335), which the next init reports.
        if has("[[leave-plan]]") && self.mode == "plan" {
            self.mode = "default".to_string();
        }
        let text = if let Some(t) = directive("reply") {
            t
        } else if has("[[settings]]") {
            self.settings_line()
        } else if has("[[long]]") {
            LONG_REPLY.to_string()
        } else {
            let texts = self.user_texts();
            let mut t = format!(
                "Fake reply {}. I see {} user texts: [{}]",
                self.msg_counter + 1,
                texts.len(),
                texts.join(" | ")
            );
            if slow {
                t.push_str(&" tick".repeat(150));
            }
            t
        };
        blocks.push(json!({"type": "text", "text": text}));
        let crash = has("[[crash]]");
        match self.api_message(blocks, chunk_delay, crash) {
            false => self.interrupted(),
            true => {
                self.write_attachment("stop_hook_summary");
                let mut model_usage = serde_json::Map::new();
                model_usage.insert(
                    self.model.clone(),
                    json!({"inputTokens": 100, "outputTokens": 20, "contextWindow": FAKE_CONTEXT_WINDOW}),
                );
                self.out(json!({
                    "type": "result", "subtype": "success", "is_error": false, "duration_ms": 5, "num_turns": 1,
                    "result": text, "stop_reason": "end_turn", "total_cost_usd": 0.0001,
                    "usage": {"input_tokens": 100, "output_tokens": 20}, "modelUsage": model_usage,
                    "terminal_reason": "completed", "uuid": new_uuid()
                }));
            }
        }
    }
}

/// The `[[background]]` workflow's progress: one phase, one agent in
/// `state`, and a second phase nothing has started in.
fn workflow_rows(state: &str) -> Value {
    json!([
        {"type": "workflow_phase", "index": 1, "title": "Look"},
        {"type": "workflow_phase", "index": 2, "title": "Report"},
        {"type": "workflow_agent", "index": 1, "label": "look:a", "phaseIndex": 1, "phaseTitle": "Look",
         "state": state, "startedAt": 1, "lastToolName": "Read"},
    ])
}

const LONG_REPLY: &str = "## Overview\n\nThis reply exercises the renderer: **bold**, *italic*, `inline code` and a [link](https://example.com).\n\nA second paragraph that is long enough to wrap across several lines in a typical conversation column, so selections can span line breaks and still map back to exact byte offsets in the Markdown source.\n\n- First point, with a nested list:\n  - nested a\n  - nested b\n- Second point\n- Third point\n\n1. Ordered one\n2. Ordered two\n\n```rust\nfn main() {\n    println!(\"hello, burrow\");\n}\n```\n\n| Column | Meaning |\n|---|---|\n| fork | a new session from a passage |\n| anchor | the highlighted passage |\n\n> A blockquote to close.\n";

/// A title for a conversation digest: three words of the branch's quote
/// (its `> ` line), else of the first user message, plus "Topic".
fn fake_title(digest: &str) -> String {
    let line = digest
        .lines()
        .find_map(|l| l.strip_prefix("> "))
        .or_else(|| digest.lines().find_map(|l| l.strip_prefix("User: ")))
        .unwrap_or("nothing");
    let words: Vec<&str> = line.split_whitespace().take(3).collect();
    format!("**Title:** \"{} Topic\".", words.join(" "))
}

/// Files sessions titled "About <word> …" (`burrowd::filing`): under the
/// topic called <word>, or under a new one when there are two.
fn fake_filing(prompt: &str) -> String {
    let listed = |letter: char| -> Vec<(String, String)> {
        prompt
            .lines()
            .filter_map(|l| {
                let (n, rest) = l.split_once(". ")?;
                n.strip_prefix(letter)?.parse::<u32>().ok()?;
                Some((n.to_string(), rest.to_string()))
            })
            .collect()
    };
    let topics = listed('T');
    let mut about: Vec<(String, Vec<String>)> = Vec::new();
    for (n, title) in listed('S') {
        let Some(word) = title
            .strip_prefix("About ")
            .and_then(|t| t.split_whitespace().next())
        else {
            continue;
        };
        match about.iter_mut().find(|a| a.0 == word) {
            Some(a) => a.1.push(n),
            None => about.push((word.to_string(), vec![n])),
        }
    }
    let mut out = String::from("Sorted:\n");
    for (word, ns) in about {
        let to = topics
            .iter()
            .find(|t| t.1.split(" (holds").next() == Some(&word))
            .map_or(format!("NEW {word}"), |t| t.0.clone());
        out.push_str(&format!("{} -> {to}\n", ns.join(", ")));
    }
    out
}

/// A topic's status (`burrowd::status`): its first session's last answer,
/// how many sessions were shown, and a line about none.
fn fake_status(prompt: &str) -> String {
    let n = prompt.lines().filter(|l| l.starts_with("<S")).count();
    let last = prompt
        .lines()
        .take_while(|l| !l.starts_with("</S1>"))
        .filter_map(|l| l.split_once("Agent] "))
        .last()
        .map_or("nothing", |l| l.1);
    format!("Brief:\nS1: {last}\n**S{n}:** {n} shown\nS9: no such session")
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if let Some(log) = std::env::var_os("FAKE_CLAUDE_LOG")
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log)
    {
        let cwd = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let _ = writeln!(
            f,
            "{}",
            json!({"argv": argv, "cwd": cwd, "pid": std::process::id()})
        );
    }
    match argv.first().map(String::as_str) {
        Some("--version") | Some("-v") => {
            println!("{VERSION}");
            return;
        }
        Some("--help") | Some("-h") => {
            println!("{}", help());
            return;
        }
        Some("auth") => {
            if std::env::var("FAKE_CLAUDE_LOGGED_OUT").is_ok() {
                println!("Not logged in");
                std::process::exit(1);
            }
            println!("{{\"loggedIn\": true, \"authMethod\": \"fake\"}}");
            return;
        }
        _ => {}
    }
    // Naming a conversation (`burrow_adapter::claude::ask_args`): the
    // prompt on stdin, a title on stdout, with the noise a model may add.
    if argv.iter().any(|a| a == "--no-session-persistence")
        && argv
            .windows(2)
            .any(|w| w[0] == "--output-format" && w[1] == "text")
    {
        if std::env::var_os("FAKE_CLAUDE_TITLE_FAIL").is_some() {
            eprintln!("title model unavailable");
            std::process::exit(1);
        }
        let mut input = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
        if input.starts_with("[Burrow: file these sessions]") {
            println!("{}", fake_filing(&input));
        } else if input.starts_with("[Burrow: write a status]") {
            println!("{}", fake_status(&input));
        } else if input.starts_with("[Burrow: write a gist]") {
            // With the noise a model may add.
            println!("**Gist:** fake keywords, test \u{b7} done: answered");
        } else if input.starts_with("[Burrow: does this wait on the person]") {
            // Thinking aloud first, as a model may.
            if input.contains("Which one?") {
                println!("It asks a question.\nWAITING: pick a soil");
            } else {
                println!("DONE");
            }
        } else {
            println!("{}", fake_title(&input));
        }
        return;
    }
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if !(args.print && args.input_stream && args.output_stream) {
        eprintln!(
            "fake-claude only supports -p --input-format stream-json --output-format stream-json"
        );
        std::process::exit(1);
    }
    let cwd = std::env::current_dir().unwrap().display().to_string();

    // Resolve the session (new, resume, fork).
    let mut chain: Vec<Value> = Vec::new();
    let mut pending_copy = Vec::new();
    let id;
    let mut path_existing = None;
    if let Some(src) = &args.resume {
        let Some(p) = find_session(src) else {
            eprintln!("No conversation found with session ID: {src}");
            std::process::exit(1);
        };
        let records: Vec<Value> = std::fs::read_to_string(&p)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        // Active chain = ancestors of the cut point (or of the last record).
        let by_uuid: std::collections::HashMap<String, Value> = records
            .iter()
            .filter_map(|r| {
                r.get("uuid")
                    .and_then(Value::as_str)
                    .map(|u| (u.to_string(), r.clone()))
            })
            .collect();
        let tip = match &args.resume_at {
            Some(u) => {
                if !by_uuid.contains_key(u) {
                    eprintln!("No message found with message.uuid of: {u}");
                    std::process::exit(1);
                }
                Some(u.clone())
            }
            None => records
                .iter()
                .rev()
                .find_map(|r| r.get("uuid").and_then(Value::as_str).map(str::to_string)),
        };
        let mut cur = tip;
        while let Some(u) = cur {
            let Some(r) = by_uuid.get(&u) else { break };
            chain.push(r.clone());
            cur = r
                .get("parentUuid")
                .and_then(Value::as_str)
                .or_else(|| r.get("logicalParentUuid").and_then(Value::as_str))
                .map(str::to_string);
        }
        chain.reverse();
        if args.fork {
            id = args.session_id.clone().unwrap_or_else(new_uuid);
            pending_copy = chain
                .iter()
                .map(|r| {
                    let mut r = r.clone();
                    r["sessionId"] = json!(id);
                    r
                })
                .collect();
        } else {
            id = src.clone();
            path_existing = Some(p);
        }
    } else {
        id = args.session_id.clone().unwrap_or_else(new_uuid);
    }
    let path = if args.no_persist {
        None
    } else {
        Some(
            path_existing
                .unwrap_or_else(|| projects_dir().join(slug(&cwd)).join(format!("{id}.jsonl"))),
        )
    };
    let last_uuid = chain
        .last()
        .and_then(|r| r.get("uuid").and_then(Value::as_str))
        .map(str::to_string);

    let (tx, rx) = mpsc::channel::<Option<Value>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(v) => {
                    if tx.send(Some(v)).is_err() {
                        return;
                    }
                }
                Err(e) => eprintln!("fake-claude: bad stdin line: {e}"),
            }
        }
        let _ = tx.send(None);
    });

    let mode = args
        .permission_mode
        .clone()
        .unwrap_or_else(|| "default".into());
    let user = user_settings();
    let model = args
        .model
        .clone()
        .or_else(|| user.get("model")?.as_str().map(str::to_string))
        .unwrap_or_else(|| DEFAULT_MODEL.into());
    let settings = match args.settings.as_deref().map(load_settings).transpose() {
        Ok(s) => s.unwrap_or(Value::Null),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let mut s = Session {
        id,
        cwd,
        model,
        effort: args.effort.clone(),
        ultracode: settings
            .get("ultracode")
            .or_else(|| user.get("ultracode"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        mode,
        path,
        chain,
        pending_copy,
        last_uuid,
        msg_counter: 0,
        process_tag: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
        args,
        queued: VecDeque::new(),
        stdin: rx,
        eof: false,
        in_turn: false,
        background: Vec::new(),
        bg_counter: 0,
        stopped: Default::default(),
    };

    loop {
        if s.queued.is_empty() && s.finish_due_background() {
            continue;
        }
        // Until the next background task ends.
        let wait = s
            .background
            .iter()
            .map(|(at, _)| at.saturating_duration_since(Instant::now()))
            .min();
        let next = if let Some(q) = s.queued.pop_front() {
            Some(q)
        } else if s.eof {
            // Background tasks keep the process alive.
            match wait {
                Some(w) => {
                    std::thread::sleep(w);
                    continue;
                }
                None => None,
            }
        } else {
            match s
                .stdin
                .recv_timeout(wait.unwrap_or(Duration::from_secs(3600)))
            {
                Ok(Some(v)) => Some(v),
                Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                    s.eof = true;
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => continue,
            }
        };
        let Some(v) = next else { break };
        match v.get("type").and_then(Value::as_str) {
            Some("user") => {
                s.in_turn = true;
                s.run_turn(&v);
                s.in_turn = false;
            }
            _ => {
                s.handle_control(&v);
            }
        }
    }
}
