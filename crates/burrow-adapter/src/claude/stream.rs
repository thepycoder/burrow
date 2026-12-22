//! `claude -p --output-format stream-json` stdout → [`AgentEvent`]s, and the
//! stdin messages we send back. Pure and stateful (tracks the current API
//! message id across `stream_event`s), so it is unit-testable without a process.

use serde_json::{Value, json};

use crate::{AgentEvent, BlockKind, PermissionAnswer};

#[derive(Debug, Default)]
pub struct StreamParser {
    current_api_id: Option<String>,
    saw_init: bool,
    /// The last top-level API message whose usage was reported (one
    /// message comes as a record per content block, all with its usage),
    /// its model, and the tokens in context after it.
    usage_of: Option<String>,
    model: Option<String>,
    used: Option<u64>,
    /// `TodoWrite` calls waiting for their result, by tool use id. The
    /// task tools (`TaskCreate`, `TaskUpdate`) change one task each, so
    /// their list needs the tasks an earlier process made: the daemon
    /// reads it from the transcript instead (re-read after each message).
    todo_writes: std::collections::HashMap<String, Value>,
}

/// What the reader should do with one stdout line.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub events: Vec<AgentEvent>,
    /// A message to write back immediately (e.g. an error reply to a control
    /// request we don't support, so the CLI doesn't wait forever).
    pub reply: Option<Value>,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

impl StreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parse_line(&mut self, line: &str) -> Parsed {
        let mut out = Parsed::default();
        let line = line.trim();
        if line.is_empty() {
            return out;
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                // Not JSON: the CLI printed something unexpected (e.g. an
                // error before stream-json kicked in). Surface it.
                out.events.push(AgentEvent::Error {
                    message: line.chars().take(500).collect(),
                });
                return out;
            }
        };
        // Subagent traffic carries a parent_tool_use_id; the main transcript
        // only needs the top-level conversation.
        let sub = v.get("parent_tool_use_id").is_some_and(|p| !p.is_null());
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "system" => match s(&v, "subtype").as_deref() {
                Some("init") => {
                    if let Some(m) = s(&v, "model") {
                        self.model = Some(m);
                    }
                    if !self.saw_init {
                        self.saw_init = true;
                        if let Some(id) = s(&v, "session_id") {
                            out.events.push(AgentEvent::SessionIdAssigned {
                                session_id: id,
                                model: s(&v, "model"),
                                permission_mode: s(&v, "permissionMode"),
                            });
                        }
                    } else {
                        // Every turn starts with one; the first is the
                        // process's first turn, which Burrow always starts.
                        out.events.push(AgentEvent::TurnStarted);
                    }
                    // The mode can change between turns, also by itself
                    // (an approved plan leaves plan mode).
                    if let Some(mode) = s(&v, "permissionMode") {
                        out.events.push(AgentEvent::PermissionModeReported { mode });
                    }
                }
                Some(
                    "task_started"
                    | "task_progress"
                    | "task_updated"
                    | "task_notification"
                    | "background_tasks_changed",
                ) => out.events.push(AgentEvent::Task(v)),
                Some("compact_boundary") if !sub => {
                    if let Some(used) = crate::context::claude_compacted(&v) {
                        self.used = Some(used);
                        out.events.push(self.context_usage(used));
                    }
                }
                _ => {}
            },
            "stream_event" if !sub => {
                self.stream_event(v.get("event").unwrap_or(&Value::Null), &mut out)
            }
            "assistant" if !sub => {
                self.message_usage(&v, &mut out);
                let blocks = v
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for b in &blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        if b.get("name").and_then(Value::as_str) == Some("TodoWrite") {
                            self.todo_writes.insert(
                                s(b, "id").unwrap_or_default(),
                                b.get("input").cloned().unwrap_or(Value::Null),
                            );
                        }
                        out.events.push(AgentEvent::ToolUse {
                            id: s(b, "id").unwrap_or_default(),
                            name: s(b, "name").unwrap_or_default(),
                            input: b.get("input").cloned().unwrap_or(Value::Null),
                        });
                    }
                }
                out.events.push(AgentEvent::MessageComplete {
                    uuid: s(&v, "uuid"),
                    role: "assistant".into(),
                });
            }
            "user" if !sub => {
                if let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                            let tool_use_id = s(b, "tool_use_id").unwrap_or_default();
                            let is_error =
                                b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                            if let Some(input) = self.todo_writes.remove(&tool_use_id)
                                && !is_error
                            {
                                out.events
                                    .push(AgentEvent::Plan(crate::plan::todos(&input)));
                            }
                            out.events.push(AgentEvent::ToolResult {
                                tool_use_id,
                                is_error,
                            });
                        }
                    }
                }
                out.events.push(AgentEvent::MessageComplete {
                    uuid: s(&v, "uuid"),
                    role: "user".into(),
                });
            }
            "result" => {
                // The window of the model the turn ran on.
                if let Some(mu) = v.get("modelUsage")
                    && crate::context::claude_result_window(mu, self.model.as_deref()).is_some()
                    && let Some(used) = self.used
                {
                    out.events.push(self.context_usage(used));
                }
                out.events.push(AgentEvent::TurnComplete {
                    is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    subtype: s(&v, "subtype").unwrap_or_default(),
                    result: s(&v, "result"),
                    cost_usd: v.get("total_cost_usd").and_then(Value::as_f64),
                });
            }
            "control_request" => {
                let req_id = s(&v, "request_id").unwrap_or_default();
                let req = v.get("request").cloned().unwrap_or(Value::Null);
                match req.get("subtype").and_then(Value::as_str) {
                    Some("can_use_tool") => out.events.push(AgentEvent::PermissionRequest {
                        request_id: req_id,
                        tool: s(&req, "tool_name").unwrap_or_default(),
                        input: req.get("input").cloned().unwrap_or(Value::Null),
                        tool_use_id: s(&req, "tool_use_id"),
                        context: burrow_protocol::PermissionContext {
                            reason: s(&req, "decision_reason").filter(|r| !r.is_empty()),
                            ..Default::default()
                        },
                    }),
                    other => {
                        out.reply = Some(control_error(
                            &req_id,
                            &format!("burrow does not handle control request {other:?}"),
                        ));
                    }
                }
            }
            "control_cancel_request" => {
                if let Some(id) = s(&v, "request_id") {
                    out.events
                        .push(AgentEvent::PermissionCancelled { request_id: id });
                }
            }
            "control_response" => {
                let response = v.get("response").unwrap_or(&Value::Null);
                if let Some(ev) = option_answer(response).or_else(|| rewind_answer(response)) {
                    out.events.push(ev);
                }
                if s(response, "request_id").is_some_and(|r| r.starts_with("burrow-stop-"))
                    && s(response, "subtype").as_deref() == Some("error")
                {
                    tracing::warn!("claude refused to stop a task: {response}");
                }
            }
            _ => {} // keep_alive, rate_limit_event, ...
        }
        out
    }

    /// A top-level assistant record: how full the context is after its
    /// API message, once per message.
    fn message_usage(&mut self, v: &Value, out: &mut Parsed) {
        let id = v.pointer("/message/id").and_then(Value::as_str);
        if id.is_some() && id == self.usage_of.as_deref() {
            return;
        }
        let Some(used) = v
            .pointer("/message/usage")
            .and_then(crate::context::claude_used)
        else {
            return;
        };
        self.usage_of = id.map(str::to_string);
        // The init's `claude-opus-5-5[1m]` says more than the message's
        // `claude-opus-5-5`.
        if let Some(m) = v.pointer("/message/model").and_then(Value::as_str)
            && !self.model.as_deref().is_some_and(|cur| cur.starts_with(m))
        {
            self.model = Some(m.to_string());
        }
        self.used = Some(used);
        out.events.push(self.context_usage(used));
    }

    fn context_usage(&self, used: u64) -> AgentEvent {
        AgentEvent::ContextUsage(burrow_protocol::ContextUsage {
            used,
            window: self
                .model
                .as_deref()
                .and_then(crate::context::claude_window),
        })
    }

    fn stream_event(&mut self, ev: &Value, out: &mut Parsed) {
        let index = ev
            .get("index")
            .and_then(Value::as_u64)
            .map(|n| n as u32)
            .unwrap_or(0);
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                let id = ev
                    .pointer("/message/id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                // Fall back to a synthetic id so deltas still group.
                let id = id.unwrap_or_else(|| format!("live_{}", uuid::Uuid::new_v4().simple()));
                self.current_api_id = Some(id.clone());
                out.events.push(AgentEvent::MessageStart { api_id: id });
            }
            "content_block_start" => {
                let kind = match ev.pointer("/content_block/type").and_then(Value::as_str) {
                    Some("text") => BlockKind::Text,
                    Some("thinking") => BlockKind::Thinking,
                    Some("tool_use") | Some("server_tool_use") => BlockKind::ToolUse,
                    _ => BlockKind::Other,
                };
                if let Some(api_id) = self.current_api_id.clone() {
                    out.events.push(AgentEvent::BlockStart {
                        api_id,
                        index,
                        kind,
                    });
                }
            }
            "content_block_delta" => {
                let Some(api_id) = self.current_api_id.clone() else {
                    return;
                };
                let d = ev.get("delta").cloned().unwrap_or(Value::Null);
                match d.get("type").and_then(Value::as_str) {
                    Some("text_delta") => out.events.push(AgentEvent::TextDelta {
                        api_id,
                        index,
                        text: s(&d, "text").unwrap_or_default(),
                    }),
                    Some("thinking_delta") => out.events.push(AgentEvent::ThinkingDelta {
                        api_id,
                        index,
                        text: s(&d, "thinking").unwrap_or_default(),
                    }),
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(api_id) = self.current_api_id.clone() {
                    out.events.push(AgentEvent::BlockStop { api_id, index });
                }
            }
            _ => {}
        }
    }
}

/// A user turn on stdin. Content is a plain string so the JSONL record looks
/// like one typed interactively.
pub fn user_message(text: &str, session_id: &str) -> Value {
    json!({
        "type": "user",
        "message": { "role": "user", "content": text },
        "parent_tool_use_id": null,
        "session_id": session_id,
    })
}

/// A user message with images: content blocks, images first (as the API
/// docs advise), then the text. Without images, as [`user_message`].
pub fn prompt_message(prompt: &crate::Prompt, session_id: &str) -> Value {
    if prompt.images.is_empty() {
        return user_message(&prompt.text, session_id);
    }
    let mut content: Vec<Value> = prompt
        .images
        .iter()
        .map(|i| {
            json!({
                "type": "image",
                "source": {"type": "base64", "media_type": i.media_type, "data": i.data},
            })
        })
        .collect();
    if !prompt.text.is_empty() {
        content.push(json!({"type": "text", "text": prompt.text}));
    }
    json!({
        "type": "user",
        "message": { "role": "user", "content": content },
        "parent_tool_use_id": null,
        "session_id": session_id,
    })
}

pub fn interrupt_request(request_id: &str) -> Value {
    json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "interrupt" } })
}

/// Request ids of live option changes start with this, so the parser can
/// tell their answers from those to other requests (e.g. interrupts).
pub const OPTION_REQUEST_PREFIX: &str = "burrow-opt-";

/// Switches the model of a running process.
/// Stops background task `task_id` (a subagent, a background command, a
/// workflow) without stopping the turn. Its answer is not waited for: the
/// task's end comes as its `task_notification`.
pub fn stop_task_request(request_id: &str, task_id: &str) -> Value {
    json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "stop_task", "task_id": task_id } })
}

pub fn set_model_request(request_id: &str, model: &str) -> Value {
    json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "set_model", "model": model } })
}

/// Switches the permission mode of a running process (`default`,
/// `acceptEdits`, `auto`, `plan`; verified on 2.1.335). It answers
/// `{"mode": ...}`, or an error for a mode it can't enter (e.g.
/// `bypassPermissions` without `--dangerously-skip-permissions`).
pub fn set_permission_mode_request(request_id: &str, mode: &str) -> Value {
    json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "set_permission_mode", "mode": mode } })
}

/// Merges flag-level settings (`effortLevel`, `ultracode`, ...) into a
/// running process.
pub fn apply_settings_request(request_id: &str, settings: Value) -> Value {
    json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "apply_flag_settings", "settings": settings } })
}

/// The answer to one of our option requests: the daemon holds messages
/// until these arrive. Answers to other requests need no action.
fn option_answer(response: &Value) -> Option<AgentEvent> {
    let request_id = s(response, "request_id").filter(|r| r.starts_with(OPTION_REQUEST_PREFIX))?;
    let failed = s(response, "subtype").as_deref() == Some("error");
    Some(AgentEvent::OptionAnswered {
        request_id,
        error: failed.then(|| s(response, "error").unwrap_or_default()),
    })
}

/// Request ids of rewinds start with this (see [`OPTION_REQUEST_PREFIX`]).
pub const REWIND_REQUEST_PREFIX: &str = "burrow-rw-";

/// Rewinds the conversation to just before user message `target` (Claude
/// Code's `rewind_conversation`, verified on 2.1.331): the session stays,
/// the next prompt is parented where `target` was, and the rewound records
/// stay in the JSONL as an abandoned branch. Without `last_seen` a target
/// with later turns is refused as a "stale target".
pub fn rewind_request(request_id: &str, target: &str, last_seen: Option<&str>) -> Value {
    let mut req = json!({ "subtype": "rewind_conversation", "target_message_uuid": target });
    if let Some(u) = last_seen {
        req["last_seen_user_message_uuid"] = json!(u);
    }
    json!({ "type": "control_request", "request_id": request_id, "request": req })
}

/// The answer to a rewind. A refusal comes as a success whose body says
/// `rewound: false` with an `error`; an old CLI answers with an error.
fn rewind_answer(response: &Value) -> Option<AgentEvent> {
    let request_id = s(response, "request_id").filter(|r| r.starts_with(REWIND_REQUEST_PREFIX))?;
    let error = if s(response, "subtype").as_deref() == Some("error") {
        Some(s(response, "error").unwrap_or_else(|| "refused".into()))
    } else {
        let body = response.get("response").unwrap_or(&Value::Null);
        (body.get("rewound").and_then(Value::as_bool) != Some(true)).then(|| {
            s(body, "error")
                .or_else(|| s(body, "reason"))
                .unwrap_or_else(|| "refused".into())
        })
    };
    Some(AgentEvent::RewindAnswered { request_id, error })
}

pub fn permission_response(request_id: &str, answer: &PermissionAnswer) -> Value {
    let inner = match answer {
        PermissionAnswer::Allow { updated_input } => {
            json!({ "behavior": "allow", "updatedInput": updated_input })
        }
        PermissionAnswer::Deny { message } => json!({ "behavior": "deny", "message": message }),
    };
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id, "response": inner },
    })
}

pub fn control_error(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "error", "request_id": request_id, "error": error },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(lines: &[&str]) -> Vec<AgentEvent> {
        let mut p = StreamParser::new();
        lines.iter().flat_map(|l| p.parse_line(l).events).collect()
    }

    #[test]
    fn streams_a_text_turn() {
        let ev = parse_all(&[
            r#"{"type":"system","subtype":"init","session_id":"S1","model":"claude-opus-5-5","permissionMode":"auto","tools":[]}"#,
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1"}},"session_id":"S1","parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"text","text":"Hello"}]},"uuid":"U1","parent_tool_use_id":null,"session_id":"S1"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello","total_cost_usd":0.01,"session_id":"S1"}"#,
        ]);
        assert_eq!(
            ev,
            vec![
                AgentEvent::SessionIdAssigned {
                    session_id: "S1".into(),
                    model: Some("claude-opus-5-5".into()),
                    permission_mode: Some("auto".into())
                },
                AgentEvent::PermissionModeReported {
                    mode: "auto".into()
                },
                AgentEvent::MessageStart {
                    api_id: "msg_1".into()
                },
                AgentEvent::BlockStart {
                    api_id: "msg_1".into(),
                    index: 0,
                    kind: BlockKind::Text
                },
                AgentEvent::TextDelta {
                    api_id: "msg_1".into(),
                    index: 0,
                    text: "Hel".into()
                },
                AgentEvent::TextDelta {
                    api_id: "msg_1".into(),
                    index: 0,
                    text: "lo".into()
                },
                AgentEvent::BlockStop {
                    api_id: "msg_1".into(),
                    index: 0
                },
                AgentEvent::MessageComplete {
                    uuid: Some("U1".into()),
                    role: "assistant".into()
                },
                AgentEvent::TurnComplete {
                    is_error: false,
                    subtype: "success".into(),
                    result: Some("Hello".into()),
                    cost_usd: Some(0.01)
                },
            ]
        );
    }

    #[test]
    fn ignores_subagent_stream_and_a_later_init_starts_a_turn() {
        let ev = parse_all(&[
            r#"{"type":"system","subtype":"init","session_id":"S1"}"#,
            r#"{"type":"system","subtype":"init","session_id":"S2"}"#,
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"m"}},"parent_tool_use_id":"toolu_9"}"#,
            r#"{"type":"assistant","message":{"content":[]},"parent_tool_use_id":"toolu_9"}"#,
        ]);
        assert!(
            matches!(&ev[0], AgentEvent::SessionIdAssigned { session_id, .. } if session_id == "S1")
        );
        assert_eq!(ev[1..], [AgentEvent::TurnStarted]);
    }

    #[test]
    fn task_events_pass_through() {
        let lines = [
            r#"{"type":"system","subtype":"task_started","task_id":"b1","task_type":"local_bash"}"#,
            r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#,
            r#"{"type":"system","subtype":"task_summary","detail":null}"#,
            r#"{"type":"system","subtype":"post_turn_summary"}"#,
        ];
        let ev = parse_all(&lines);
        assert_eq!(ev.len(), 2);
        assert!(matches!(&ev[0], AgentEvent::Task(v) if v["task_id"] == "b1"));
    }

    #[test]
    fn permission_request_and_unknown_control() {
        let mut p = StreamParser::new();
        let r = p.parse_line(
            r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"},"tool_use_id":"toolu_1"}}"#,
        );
        assert_eq!(
            r.events,
            vec![AgentEvent::PermissionRequest {
                request_id: "r1".into(),
                tool: "Bash".into(),
                input: json!({"command": "ls"}),
                tool_use_id: Some("toolu_1".into()),
                context: Default::default(),
            }]
        );
        assert!(r.reply.is_none());
        let r = p.parse_line(
            r#"{"type":"control_request","request_id":"r2","request":{"subtype":"hook_callback"}}"#,
        );
        assert!(r.events.is_empty());
        assert_eq!(r.reply.unwrap()["response"]["subtype"], "error");
    }

    #[test]
    fn stdin_shapes() {
        assert_eq!(
            permission_response(
                "r1",
                &PermissionAnswer::Allow {
                    updated_input: json!({"a": 1})
                }
            )["response"]["response"]["behavior"],
            "allow"
        );
        assert_eq!(user_message("hi", "")["message"]["content"], "hi");
        let plain = crate::Prompt::text("hi");
        assert_eq!(prompt_message(&plain, "s"), user_message("hi", "s"));
        let with_image = crate::Prompt {
            text: "what is this?".into(),
            images: vec![crate::PromptImage {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
                path: "/tmp/a.png".into(),
            }],
        };
        let m = prompt_message(&with_image, "s");
        assert_eq!(
            m["message"]["content"],
            json!([
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
                {"type": "text", "text": "what is this?"},
            ])
        );
        assert_eq!(m["session_id"], "s");
        assert_eq!(interrupt_request("x")["request"]["subtype"], "interrupt");
        let m = set_model_request("burrow-opt-1", "claude-sonnet-5-5");
        assert_eq!(m["request"]["subtype"], "set_model");
        assert_eq!(m["request"]["model"], "claude-sonnet-5-5");
        let a = apply_settings_request("burrow-opt-2", json!({"effortLevel": null}));
        assert_eq!(a["request"]["subtype"], "apply_flag_settings");
        assert!(a["request"]["settings"]["effortLevel"].is_null());
    }

    #[test]
    fn only_answers_to_option_changes_are_reported() {
        let ev = parse_all(&[
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"burrow-opt-1","response":{"model":"claude-sonnet-5-5"}}}"#,
            r#"{"type":"control_response","response":{"subtype":"error","request_id":"burrow-int-1","error":"no turn running"}}"#,
            r#"{"type":"control_response","response":{"subtype":"error","request_id":"burrow-opt-2","error":"unknown subtype"}}"#,
        ]);
        assert_eq!(
            ev,
            vec![
                AgentEvent::OptionAnswered {
                    request_id: "burrow-opt-1".into(),
                    error: None
                },
                AgentEvent::OptionAnswered {
                    request_id: "burrow-opt-2".into(),
                    error: Some("unknown subtype".into())
                }
            ]
        );
    }

    #[test]
    fn rewind_answers() {
        let r = rewind_request("burrow-rw-1", "u2", Some("u3"));
        assert_eq!(r["request"]["subtype"], "rewind_conversation");
        assert_eq!(r["request"]["target_message_uuid"], "u2");
        assert_eq!(r["request"]["last_seen_user_message_uuid"], "u3");
        assert!(
            rewind_request("x", "u", None)["request"]
                .get("last_seen_user_message_uuid")
                .is_none()
        );
        // As 2.1.331 answers: done, refused, and an old CLI's error.
        let ev = parse_all(&[
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"burrow-rw-1","response":{"rewound":true,"targetMessageUuid":"u2","prefillText":"hi","precedingAssistantUuid":"a1"}}}"#,
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"burrow-rw-2","response":{"rewound":false,"prefillText":null,"precedingAssistantUuid":null,"error":"stale target","reason":"stale_target"}}}"#,
            r#"{"type":"control_response","response":{"subtype":"error","request_id":"burrow-rw-3","error":"Unsupported control request subtype: rewind_conversation"}}"#,
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"burrow-int-1","response":{}}}"#,
        ]);
        assert_eq!(
            ev,
            vec![
                AgentEvent::RewindAnswered {
                    request_id: "burrow-rw-1".into(),
                    error: None
                },
                AgentEvent::RewindAnswered {
                    request_id: "burrow-rw-2".into(),
                    error: Some("stale target".into())
                },
                AgentEvent::RewindAnswered {
                    request_id: "burrow-rw-3".into(),
                    error: Some("Unsupported control request subtype: rewind_conversation".into())
                },
            ]
        );
    }

    #[test]
    fn reports_context_use_once_per_message_and_the_window_at_the_end() {
        // Shapes from a 2.1.353 haiku turn: one API message comes as a
        // record per content block, each with the message's usage.
        let usage = r#""usage":{"input_tokens":2,"cache_creation_input_tokens":25147,"cache_read_input_tokens":11901,"output_tokens":4}"#;
        let ev = parse_all(&[
            r#"{"type":"system","subtype":"init","session_id":"S1","model":"claude-ctx-test","tools":[]}"#,
            &format!(
                r#"{{"type":"assistant","message":{{"id":"msg_1","model":"claude-ctx-test","content":[{{"type":"thinking","thinking":""}}],{usage}}},"parent_tool_use_id":null}}"#
            ),
            &format!(
                r#"{{"type":"assistant","message":{{"id":"msg_1","model":"claude-ctx-test","content":[{{"type":"text","text":"Hi"}}],{usage}}},"parent_tool_use_id":null}}"#
            ),
            // A subagent's message isn't the thread's context.
            r#"{"type":"assistant","message":{"id":"msg_9","model":"claude-ctx-test","content":[],"usage":{"input_tokens":900000}},"parent_tool_use_id":"toolu_1"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Hi","modelUsage":{"claude-ctx-test":{"inputTokens":2,"outputTokens":7,"contextWindow":1000000,"maxOutputTokens":128000}}}"#,
        ]);
        let ctx: Vec<_> = ev
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ContextUsage(c) => Some(*c),
                _ => None,
            })
            .collect();
        use burrow_protocol::ContextUsage;
        assert_eq!(
            ctx,
            vec![
                ContextUsage {
                    used: 37054,
                    window: None
                },
                ContextUsage {
                    used: 37054,
                    window: Some(1_000_000)
                },
            ]
        );
        // Before the turn's end.
        let at = ev
            .iter()
            .position(|e| matches!(e, AgentEvent::TurnComplete { .. }))
            .unwrap();
        assert!(matches!(ev[at - 1], AgentEvent::ContextUsage(_)));
        // A compaction leaves less.
        let ev = parse_all(&[
            r#"{"type":"system","subtype":"init","session_id":"S1","model":"claude-opus-5-5[1m]","tools":[]}"#,
            r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":371174,"post_tokens":27455}}"#,
        ]);
        assert!(ev.contains(&AgentEvent::ContextUsage(ContextUsage {
            used: 27455,
            window: Some(1_000_000)
        })));
    }

    #[test]
    fn non_json_line_is_an_error_event() {
        let ev = parse_all(&["Error: unknown option '--bogus'"]);
        assert!(matches!(&ev[0], AgentEvent::Error { message } if message.contains("--bogus")));
    }

    #[test]
    fn a_todo_write_sets_the_plan_once_it_worked() {
        let ev = parse_all(&[
            r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"tool_use","id":"t1","name":"TodoWrite","input":{"todos":[{"content":"Read","status":"completed","activeForm":"Reading"},{"content":"Fix","status":"in_progress","activeForm":"Fixing"}]}}]},"uuid":"A1","parent_tool_use_id":null}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"Todos have been modified successfully."}]},"uuid":"U1","parent_tool_use_id":null}"#,
            // A subagent's list is its own.
            r#"{"type":"assistant","message":{"id":"msg_2","content":[{"type":"tool_use","id":"t2","name":"TodoWrite","input":{"todos":[]}}]},"uuid":"A2","parent_tool_use_id":"task_1"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"ok"}]},"uuid":"U2","parent_tool_use_id":"task_1"}"#,
        ]);
        let plans: Vec<_> = ev
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Plan(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(plans.len(), 1, "{ev:?}");
        assert_eq!(plans[0].len(), 2);
        assert_eq!(plans[0][1].label(), "Fixing");
        // The plan comes before the result that made it.
        assert!(matches!(ev[2], AgentEvent::Plan(_)), "{ev:?}");
    }
}
