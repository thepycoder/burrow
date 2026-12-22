//! ACP question forms: an `elicitation/create` request with a form
//! `requestedSchema` becomes Burrow's questions card (a
//! [`AgentEvent::PermissionRequest`] for `AskUserQuestion`, whose input is
//! Claude Code's `{questions: [{question, header?, options, multiSelect}]}`),
//! and the card's answers become the elicitation's `accept` content. Skip
//! is `decline`; an interrupt answers `cancel`.
//!
//! A client offers forms with `clientCapabilities.elicitation.form` at
//! `initialize` ([`capability`]). The schemas seen so far (one property per
//! question, in display order):
//!
//! * Antigravity's `ask_question` (1.5.25, 1.6.1): `q1`, `q2`, ... with the
//!   question as `title`, single choice as `oneOf: [{const, title}]`,
//!   multiple choice as `type: "array", items: {anyOf: [...]}`, and a
//!   write-in `q1_other` next to each.
//! * OpenCode's `question` tool (2.6.7): `q0`, `q1`, ... with the header as
//!   `title` and the question as `description`, options with a
//!   `description` each, and a write-in `q0_custom`.
//! * Copilot's `ask_user` (1.0.118): the model writes the schema itself:
//!   any keys, `oneOf` choices, plain strings for text, a `default`;
//!   `message` holds the explanation, often several paragraphs. A typed
//!   answer may go in a choice property (its own UI allows that).
//!
//! An elicitation that isn't such a form (URL mode, no properties) is
//! declined without a card.

use serde_json::{Map, Value, json};

use crate::{AgentEvent, PermissionAnswer};

/// The `clientCapabilities.elicitation` value: forms only (no URL mode).
pub fn capability() -> Value {
    json!({"form": {}})
}

/// Suffixes of a write-in property that goes with the choice before it.
const OTHER_SUFFIXES: [&str; 2] = ["_other", "_custom"];

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Text,
    Choice,
    Multi,
    Bool,
    Number { integer: bool },
}

#[derive(Debug, Clone, PartialEq)]
struct Choice {
    value: Value,
    label: String,
    description: String,
}

/// One question of a form: a property of the schema, with its write-in
/// companion if it has one.
#[derive(Debug, Clone, PartialEq)]
struct Field {
    key: String,
    other: Option<String>,
    /// Unique within the form: the card's answers are keyed by it.
    question: String,
    header: Option<String>,
    kind: Kind,
    options: Vec<Choice>,
}

/// A form an agent is waiting on.
#[derive(Debug, Clone, PartialEq)]
pub struct Form {
    rpc_id: Value,
    fields: Vec<Field>,
    tool_use_id: Option<String>,
    /// The request's `message`, when it says more than "Questions".
    message: Option<String>,
}

/// The reply to an elicitation: `accept` (with `content`), `decline` or
/// `cancel`.
pub fn reply(id: &Value, action: &str, content: Option<Map<String, Value>>) -> Value {
    let mut result = json!({"action": action});
    if let Some(c) = content {
        result["content"] = Value::Object(c);
    }
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// Declines an elicitation Burrow has no card for.
pub fn decline(id: &Value) -> Value {
    reply(id, "decline", None)
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn trimmed(v: &Value, k: &str) -> Option<String> {
    str_of(v, k)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The choices of a `oneOf` / `anyOf` (`[{const, title, description}]`) or
/// `enum` (+ `enumNames`) schema.
fn choices(schema: &Value) -> Vec<Choice> {
    if let Some(items) = schema
        .get("oneOf")
        .or_else(|| schema.get("anyOf"))
        .and_then(Value::as_array)
    {
        return items
            .iter()
            .filter_map(|item| {
                let value = item.get("const")?.clone();
                let label = trimmed(item, "title").unwrap_or_else(|| label_of(&value));
                Some(Choice {
                    value,
                    label,
                    description: trimmed(item, "description").unwrap_or_default(),
                })
            })
            .collect();
    }
    let Some(values) = schema.get("enum").and_then(Value::as_array) else {
        return Vec::new();
    };
    let names = schema.get("enumNames").and_then(Value::as_array);
    values
        .iter()
        .enumerate()
        .map(|(i, v)| Choice {
            value: v.clone(),
            label: names
                .and_then(|n| n.get(i))
                .and_then(Value::as_str)
                .map_or_else(|| label_of(v), str::to_string),
            description: String::new(),
        })
        .collect()
}

fn label_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The property names of `requestedSchema` in the order the agent wrote
/// them (a `serde_json::Map` sorts its keys), read from the request line.
fn property_order(line: &str) -> Vec<String> {
    use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};

    struct Keys(Vec<String>);
    impl<'de> Deserialize<'de> for Keys {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Keys;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Keys, A::Error> {
                    let mut keys = Vec::new();
                    while let Some((k, IgnoredAny)) = m.next_entry::<String, IgnoredAny>()? {
                        keys.push(k);
                    }
                    Ok(Keys(keys))
                }
            }
            d.deserialize_map(V)
        }
    }
    #[derive(serde::Deserialize)]
    struct Schema {
        properties: Option<Keys>,
    }
    #[derive(serde::Deserialize)]
    struct Params {
        #[serde(rename = "requestedSchema")]
        schema: Option<Schema>,
    }
    #[derive(serde::Deserialize)]
    struct Line {
        params: Option<Params>,
    }
    serde_json::from_str::<Line>(line)
        .ok()
        .and_then(|l| l.params?.schema?.properties)
        .map_or_else(Vec::new, |k| k.0)
}

/// Generic messages that only announce the form.
fn says_nothing(message: &str) -> bool {
    let m = message.trim().trim_end_matches('.').to_ascii_lowercase();
    m == "questions"
        || m == "question"
        || (m.starts_with("the agent has ") && m.ends_with("question"))
        || (m.starts_with("the agent has ") && m.ends_with("questions"))
}

impl Form {
    /// The form `params` of an `elicitation/create` request asks for, or
    /// `None` when it is no question form. `line` is the request as
    /// received, for the order of the questions.
    pub fn parse(rpc_id: Value, params: &Value, line: &str) -> Option<Form> {
        if str_of(params, "mode").is_some_and(|m| m != "form") {
            return None;
        }
        let props = params
            .pointer("/requestedSchema/properties")
            .and_then(Value::as_object)?;
        let mut keys: Vec<String> = property_order(line)
            .into_iter()
            .filter(|k| props.contains_key(k))
            .collect();
        for k in props.keys() {
            if !keys.contains(k) {
                keys.push(k.clone());
            }
        }
        let companion_of = |k: &str| {
            OTHER_SUFFIXES
                .iter()
                .find_map(|s| k.strip_suffix(s))
                .filter(|base| props.contains_key(*base))
                .map(str::to_string)
        };
        let message = trimmed(params, "message");
        let mut fields: Vec<Field> = Vec::new();
        for key in &keys {
            if companion_of(key).is_some() {
                continue;
            }
            let schema = &props[key];
            let other = OTHER_SUFFIXES
                .iter()
                .map(|s| format!("{key}{s}"))
                .find(|k| props.contains_key(k));
            let ty = str_of(schema, "type").unwrap_or("");
            let (kind, options) = match ty {
                "array" => {
                    let items = schema.get("items").unwrap_or(&Value::Null);
                    let options = choices(items);
                    if options.is_empty() {
                        (Kind::Text, options)
                    } else {
                        (Kind::Multi, options)
                    }
                }
                "boolean" => (
                    Kind::Bool,
                    vec![
                        Choice {
                            value: Value::Bool(true),
                            label: "Yes".into(),
                            description: String::new(),
                        },
                        Choice {
                            value: Value::Bool(false),
                            label: "No".into(),
                            description: String::new(),
                        },
                    ],
                ),
                "number" | "integer" => (
                    Kind::Number {
                        integer: ty == "integer",
                    },
                    Vec::new(),
                ),
                _ => {
                    let options = choices(schema);
                    if options.is_empty() {
                        (Kind::Text, options)
                    } else {
                        (Kind::Choice, options)
                    }
                }
            };
            let title = trimmed(schema, "title");
            let description = trimmed(schema, "description");
            let (header, question) = match (title, description) {
                (Some(t), Some(d)) if t != d => (Some(t), d),
                (Some(t), _) => (None, t),
                (None, Some(d)) => (None, d),
                (None, None) if props.len() == 1 => {
                    (None, message.clone().unwrap_or_else(|| key.clone()))
                }
                (None, None) => (None, key.clone()),
            };
            let mut unique = question.clone();
            let mut n = 2;
            while fields.iter().any(|f| f.question == unique) {
                unique = format!("{question} ({n})");
                n += 1;
            }
            fields.push(Field {
                key: key.clone(),
                other,
                question: unique,
                header,
                kind,
                options,
            });
        }
        if fields.is_empty() {
            return None;
        }
        Some(Form {
            rpc_id,
            fields,
            tool_use_id: trimmed(params, "toolCallId").or_else(|| trimmed(params, "elicitationId")),
            message: message.filter(|m| !says_nothing(m)),
        })
    }

    /// The card's input: `AskUserQuestion`'s `{questions: [...]}`.
    pub fn input(&self) -> Value {
        let questions: Vec<Value> = self
            .fields
            .iter()
            .map(|f| {
                let mut q = json!({
                    "question": f.question,
                    "options": f.options.iter().map(|o| json!({
                        "label": o.label,
                        "description": o.description,
                    })).collect::<Vec<_>>(),
                    "multiSelect": f.kind == Kind::Multi,
                });
                if let Some(h) = &f.header {
                    q["header"] = Value::String(h.clone());
                }
                q
            })
            .collect();
        json!({ "questions": questions })
    }

    /// The questions card for this form, as request `request_id`.
    pub fn request(&self, request_id: String) -> AgentEvent {
        AgentEvent::PermissionRequest {
            request_id,
            tool: "AskUserQuestion".into(),
            input: self.input(),
            tool_use_id: self.tool_use_id.clone(),
            context: burrow_protocol::PermissionContext {
                intention: self.message.clone(),
                ..Default::default()
            },
        }
    }

    /// The reply to the card's answer: `accept` with the answers in the
    /// schema's terms, or `decline` for Skip.
    pub fn answer(&self, answer: &PermissionAnswer) -> Value {
        match answer {
            PermissionAnswer::Allow { updated_input } => {
                reply(&self.rpc_id, "accept", Some(self.content(updated_input)))
            }
            PermissionAnswer::Deny { .. } => decline(&self.rpc_id),
        }
    }

    /// The reply when the turn is interrupted.
    pub fn cancel(&self) -> Value {
        reply(&self.rpc_id, "cancel", None)
    }

    /// `AskUserQuestion`'s `updated_input` (`{answers: {question: answer}}`,
    /// several picks joined with ", ") as the form's `content`.
    fn content(&self, updated_input: &Value) -> Map<String, Value> {
        let mut content = Map::new();
        let answers = updated_input.get("answers").and_then(Value::as_object);
        for f in &self.fields {
            let Some(ans) = answers
                .and_then(|a| a.get(&f.question))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let typed = |content: &mut Map<String, Value>, v: Value| match &f.other {
                Some(o) => content.insert(o.clone(), Value::String(ans.to_string())),
                None => content.insert(f.key.clone(), v),
            };
            let picked = |ans: &str| {
                f.options
                    .iter()
                    .find(|o| o.label == ans)
                    .or_else(|| f.options.iter().find(|o| label_of(&o.value) == ans))
                    .map(|o| o.value.clone())
            };
            match f.kind {
                Kind::Text => {
                    content.insert(f.key.clone(), Value::String(ans.to_string()));
                }
                Kind::Choice | Kind::Bool => match picked(ans) {
                    Some(v) => {
                        content.insert(f.key.clone(), v);
                    }
                    None => {
                        typed(&mut content, Value::String(ans.to_string()));
                    }
                },
                Kind::Multi => match match_multi(ans, &f.options) {
                    Some(vs) => {
                        content.insert(f.key.clone(), Value::Array(vs));
                    }
                    None => {
                        typed(&mut content, json!([ans]));
                    }
                },
                Kind::Number { integer } => {
                    let v = if integer {
                        ans.parse::<i64>().ok().map(Value::from)
                    } else {
                        ans.parse::<f64>()
                            .ok()
                            .and_then(|n| serde_json::Number::from_f64(n).map(Value::Number))
                    };
                    content.insert(
                        f.key.clone(),
                        v.unwrap_or_else(|| Value::String(ans.to_string())),
                    );
                }
            }
        }
        content
    }
}

/// Splits a multiple-choice answer (labels joined with ", ") back into the
/// options' values; labels may contain ", " themselves.
fn match_multi(ans: &str, options: &[Choice]) -> Option<Vec<Value>> {
    fn step(
        rest: &str,
        options: &[Choice],
        failed: &mut std::collections::HashSet<usize>,
    ) -> Option<Vec<Value>> {
        if failed.contains(&rest.len()) {
            return None;
        }
        for o in options.iter().filter(|o| !o.label.is_empty()) {
            if rest == o.label {
                return Some(vec![o.value.clone()]);
            }
            if let Some(after) = rest
                .strip_prefix(o.label.as_str())
                .and_then(|r| r.strip_prefix(", "))
                && let Some(tail) = step(after, options, failed)
            {
                let mut out = vec![o.value.clone()];
                out.extend(tail.into_iter().filter(|t| *t != o.value));
                return Some(out);
            }
        }
        failed.insert(rest.len());
        None
    }
    step(ans, options, &mut std::collections::HashSet::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The form of request 7 with `params`, written as the agent sends
    /// it (a `json!` value would sort the properties).
    fn form(params: &str) -> Form {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"elicitation/create","params":{params}}}"#
        );
        let v: Value = serde_json::from_str(params).unwrap();
        Form::parse(json!(7), &v, &line).expect("a form")
    }

    fn accept(f: &Form, answers: Value) -> Value {
        let mut input = f.input();
        input["answers"] = answers;
        f.answer(&PermissionAnswer::Allow {
            updated_input: input,
        })
    }

    /// Antigravity 1.6.1's `ask_question`, captured live.
    fn antigravity() -> &'static str {
        r#"{
            "sessionId": "S", "toolCallId": "call_2085218038877627397", "mode": "form",
            "message": "The agent has 2 questions.",
            "requestedSchema": {"type": "object", "properties": {
                "q1": {"type": "array", "title": "Which fruits do you like?", "items": {"anyOf": [
                    {"const": "1", "title": "Apple"}, {"const": "2", "title": "Pear"}, {"const": "3", "title": "Plum"}]}},
                "q1_other": {"type": "string", "title": "Other", "description": "Optional free-form answer to: Which fruits do you like?"},
                "q2": {"type": "string", "title": "Do you want tea?", "oneOf": [
                    {"const": "1", "title": "Yes"}, {"const": "2", "title": "No"}]},
                "q2_other": {"type": "string", "title": "Other", "description": "Optional free-form answer to: Do you want tea?"}
            }}
        }"#
    }

    #[test]
    fn antigravity_ask_question_round_trip() {
        let f = form(antigravity());
        assert_eq!(
            f.input(),
            json!({"questions": [
                {"question": "Which fruits do you like?", "multiSelect": true, "options": [
                    {"label": "Apple", "description": ""}, {"label": "Pear", "description": ""},
                    {"label": "Plum", "description": ""}]},
                {"question": "Do you want tea?", "multiSelect": false, "options": [
                    {"label": "Yes", "description": ""}, {"label": "No", "description": ""}]},
            ]})
        );
        let AgentEvent::PermissionRequest {
            tool,
            tool_use_id,
            context,
            ..
        } = f.request("r".into())
        else {
            panic!()
        };
        assert_eq!(tool, "AskUserQuestion");
        assert_eq!(tool_use_id.as_deref(), Some("call_2085218038877627397"));
        // "The agent has 2 questions." says nothing the card doesn't.
        assert_eq!(context.intention, None);
        assert_eq!(
            accept(
                &f,
                json!({"Which fruits do you like?": "Apple, Plum", "Do you want tea?": "No"})
            ),
            json!({"jsonrpc": "2.0", "id": 7, "result": {"action": "accept", "content": {
                "q1": ["1", "3"], "q2": "2"}}})
        );
        // Typed answers go to the write-in properties.
        assert_eq!(
            accept(
                &f,
                json!({"Which fruits do you like?": "Kiwi", "Do you want tea?": "Coffee"})
            )["result"]["content"],
            json!({"q1_other": "Kiwi", "q2_other": "Coffee"})
        );
    }

    #[test]
    fn opencode_question_round_trip() {
        // OpenCode 2.6.7's `question` tool, captured live.
        let f = form(
            r#"{
            "mode": "form", "sessionId": "ses_1", "toolCallId": "call-ba57", "message": "Questions",
            "requestedSchema": {"type": "object", "required": [], "properties": {
                "q0": {"type": "array", "title": "Favorite fruits", "description": "Which fruits do you like? (Select all that apply.)",
                    "items": {"anyOf": [
                        {"const": "Apple", "title": "Apple", "description": "You like apples."},
                        {"const": "Pear", "title": "Pear", "description": "You like pears."}]}},
                "q0_custom": {"type": "string", "title": "Favorite fruits (other)", "description": "Add your own answer"},
                "q1": {"type": "string", "title": "Tea", "description": "Do you want tea?", "oneOf": [
                    {"const": "Yes", "title": "Yes", "description": "You want tea."},
                    {"const": "No", "title": "No", "description": "You don't want tea."}]},
                "q1_custom": {"type": "string", "title": "Tea (other)", "description": "Type your own answer"}
            }}
        }"#,
        );
        let input = f.input();
        assert_eq!(input["questions"][0]["header"], "Favorite fruits");
        assert_eq!(
            input["questions"][0]["question"],
            "Which fruits do you like? (Select all that apply.)"
        );
        assert_eq!(
            input["questions"][0]["options"][1],
            json!({"label": "Pear", "description": "You like pears."})
        );
        assert_eq!(input["questions"][1]["question"], "Do you want tea?");
        assert_eq!(input["questions"].as_array().unwrap().len(), 2);
        assert_eq!(
            accept(
                &f,
                json!({"Which fruits do you like? (Select all that apply.)": "Pear", "Do you want tea?": "Only green tea"})
            )["result"]["content"],
            json!({"q0": ["Pear"], "q1_custom": "Only green tea"})
        );
    }

    #[test]
    fn copilot_ask_user_keeps_the_agents_order_and_message() {
        // Copilot 1.0.118's `ask_user` (arguments from a real session log).
        let params = r#"{
            "sessionId": "S", "toolCallId": "toolu_01", "mode": "form",
            "message": "I've finished the analysis. Four design questions before I start building.",
            "requestedSchema": {"properties": {
                "hmi": {"type": "string", "title": "HMI technology", "oneOf": [
                    {"const": "web", "title": "Browser-based HMI - recommended"},
                    {"const": "qt", "title": "Qt desktop window (PySide2)"}], "default": "web"},
                "fidelity": {"type": "string", "title": "Emulation fidelity", "oneOf": [
                    {"const": "literal", "title": "Literal port"},
                    {"const": "behavioural", "title": "Simplified behavioural model"}]},
                "cteso": {"type": "string", "title": "Cteso simulation",
                    "description": "Anything you know about how Cteso behaves.",
                    "default": "Behavioural simulation is fine"},
                "parallel": {"type": "boolean", "title": "Run checks in parallel?"},
                "agents": {"type": "integer", "title": "How many agents?"}
            }, "required": ["hmi", "fidelity"]}
        }"#;
        let f = form(params);
        let input = f.input();
        let qs: Vec<&str> = input["questions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|q| q["question"].as_str().unwrap())
            .collect();
        assert_eq!(
            qs,
            [
                "HMI technology",
                "Emulation fidelity",
                "Anything you know about how Cteso behaves.",
                "Run checks in parallel?",
                "How many agents?"
            ]
        );
        assert_eq!(input["questions"][2]["header"], "Cteso simulation");
        assert_eq!(input["questions"][3]["options"][0]["label"], "Yes");
        let AgentEvent::PermissionRequest { context, .. } = f.request("r".into()) else {
            panic!()
        };
        assert_eq!(
            context.intention.as_deref(),
            Some("I've finished the analysis. Four design questions before I start building.")
        );
        // A typed answer to a choice without a write-in property goes in
        // the choice itself, as Copilot's own UI does.
        assert_eq!(
            accept(
                &f,
                json!({
                    "HMI technology": "Browser-based HMI - recommended",
                    "Emulation fidelity": "Literal, but ask me about quirks",
                    "Anything you know about how Cteso behaves.": "Nothing yet",
                    "Run checks in parallel?": "No",
                    "How many agents?": "3",
                })
            )["result"]["content"],
            json!({"hmi": "web", "fidelity": "Literal, but ask me about quirks",
                "cteso": "Nothing yet", "parallel": false, "agents": 3})
        );
    }

    #[test]
    fn skip_cancel_and_other_elicitations() {
        let f = form(antigravity());
        assert_eq!(
            f.answer(&PermissionAnswer::Deny {
                message: "skip".into()
            }),
            json!({"jsonrpc": "2.0", "id": 7, "result": {"action": "decline"}})
        );
        assert_eq!(f.cancel()["result"], json!({"action": "cancel"}));
        // URL mode and empty schemas get no card.
        let url = json!({"mode": "url", "url": "https://example.com/auth"});
        assert!(Form::parse(json!(1), &url, "").is_none());
        let empty =
            json!({"mode": "form", "requestedSchema": {"type": "object", "properties": {}}});
        assert!(Form::parse(json!(1), &empty, "").is_none());
        assert_eq!(
            decline(&json!(3)),
            json!({"jsonrpc": "2.0", "id": 3, "result": {"action": "decline"}})
        );
    }

    #[test]
    fn multi_select_labels_with_commas_and_lone_write_ins() {
        let f = form(
            r#"{"requestedSchema": {"properties": {
            "q2": {"type": "array", "title": "Which features?", "items": {"anyOf": [
                {"const": "f_auth", "title": "Auth, SSO"}, {"const": "f_bill", "title": "Billing"},
                {"const": "f_logs", "title": "Logs"}]}},
            "q3_other": {"type": "string", "title": "Any extra notes?"},
            "dup": {"type": "string", "title": "Which features?"}
        }}}"#,
        );
        let input = f.input();
        assert_eq!(input["questions"][1]["question"], "Any extra notes?");
        assert_eq!(input["questions"][1]["options"], json!([]));
        assert_eq!(input["questions"][2]["question"], "Which features? (2)");
        assert_eq!(
            accept(
                &f,
                json!({"Which features?": "Auth, SSO, Logs", "Any extra notes?": "Keep it small"})
            )["result"]["content"],
            json!({"q2": ["f_auth", "f_logs"], "q3_other": "Keep it small"})
        );
        // No properties order in the line: the map's order, still all there.
        let params = json!({"requestedSchema": {"properties": {"b": {"type": "string"}, "a": {"type": "string"}}}});
        let f = Form::parse(json!(1), &params, "not json").unwrap();
        assert_eq!(f.input()["questions"].as_array().unwrap().len(), 2);
    }
}
