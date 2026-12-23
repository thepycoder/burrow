//! The models an agent offers, as it lists them itself, so pickers follow
//! new releases without a Burrow update (docs/MODELS.md).
//!
//! * Claude Code: the `initialize` control request of `claude -p`
//!   stream-json ([`probe_claude`]); no prompt is sent.
//! * Codex: `model/list` of `codex app-server` ([`probe_codex`]).
//! * ACP agents (Copilot, Antigravity): the `model` option of the
//!   `configOptions` a session opens with, or the older `models` block
//!   ([`acp_models`]); their adapters report it as
//!   [`crate::AgentEvent::ModelsListed`].

use std::process::Stdio;
use std::time::Duration;

use anyhow::Context as _;
use burrow_protocol::AgentModel;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// How long a probe may take before it is given up.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Asks Claude Code (`cmd` is its bare command: binary and environment)
/// for its models.
pub async fn probe_claude(mut cmd: Command) -> anyhow::Result<Vec<AgentModel>> {
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ]);
    let init = json!({"type": "control_request", "request_id": "burrow-models",
        "request": {"subtype": "initialize"}});
    let resp = exchange(cmd, &[init], |v| {
        v.get("type").and_then(Value::as_str) == Some("control_response")
            && v.pointer("/response/request_id").and_then(Value::as_str) == Some("burrow-models")
    })
    .await
    .context("asking Claude Code for its models")?;
    if let Some(e) = resp.pointer("/response/error").and_then(Value::as_str) {
        anyhow::bail!("Claude Code: {e}");
    }
    Ok(claude_models(
        resp.pointer("/response/response/models")
            .unwrap_or(&Value::Null),
    ))
}

/// Asks Codex (`cmd`: its bare command) for its models.
pub async fn probe_codex(mut cmd: Command) -> anyhow::Result<Vec<AgentModel>> {
    cmd.arg("app-server");
    let init = json!({"id": 1, "method": "initialize", "params": {
        "clientInfo": {"name": "burrow", "title": "Burrow", "version": env!("CARGO_PKG_VERSION")}}});
    let initialized = json!({"method": "initialized"});
    let list = json!({"id": 2, "method": "model/list", "params": {}});
    let resp = exchange(cmd, &[init, initialized, list], |v| {
        v.get("id").and_then(Value::as_i64) == Some(2)
    })
    .await
    .context("asking Codex for its models")?;
    if let Some(e) = resp.get("error") {
        anyhow::bail!("Codex: {e}");
    }
    Ok(codex_models(
        resp.pointer("/result/data").unwrap_or(&Value::Null),
    ))
}

/// Runs `cmd`, writes `lines` to it (one JSON message each), and returns
/// the first message it prints that `wanted` accepts. The process is
/// killed afterwards.
async fn exchange(
    mut cmd: Command,
    lines: &[Value],
    wanted: impl Fn(&Value) -> bool,
) -> anyhow::Result<Value> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .current_dir(std::env::temp_dir())
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("starting it")?;
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let run = async {
        for l in lines {
            stdin.write_all(format!("{l}\n").as_bytes()).await?;
        }
        stdin.flush().await?;
        while let Some(l) = out.next_line().await? {
            if let Ok(v) = serde_json::from_str::<Value>(&l)
                && wanted(&v)
            {
                return Ok(v);
            }
        }
        anyhow::bail!("it ended without answering")
    };
    let r = tokio::time::timeout(PROBE_TIMEOUT, run)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in {PROBE_TIMEOUT:?}")));
    let _ = child.kill().await;
    r
}

/// Claude Code's `models` list: one per real model (its aliases resolved:
/// `opus` is `claude-opus-5-6`), with the efforts each takes; the one
/// behind `default` is the default. The `default` entry itself is left out.
pub fn claude_models(list: &Value) -> Vec<AgentModel> {
    let items = list.as_array().map(Vec::as_slice).unwrap_or_default();
    let resolved = |o: &Value| {
        o.get("resolvedModel")
            .or_else(|| o.get("value"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let default = items
        .iter()
        .find(|o| o.get("value").and_then(Value::as_str) == Some("default"))
        .and_then(resolved);
    let mut out: Vec<AgentModel> = Vec::new();
    for o in items {
        if o.get("value").and_then(Value::as_str) == Some("default") {
            continue;
        }
        let Some(id) = resolved(o) else { continue };
        if out.iter().any(|m| m.id == id) {
            continue;
        }
        let name = o
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        out.push(AgentModel {
            default: default.as_deref() == Some(id.as_str()),
            efforts: strings(o.get("supportedEffortLevels")),
            id,
            name,
            provider: String::new(),
        });
    }
    out
}

/// Codex's `model/list` data: the visible models in its order, with their
/// efforts and its default. "GPT-6.3-Astra" reads "GPT-6.3 Astra".
pub fn codex_models(data: &Value) -> Vec<AgentModel> {
    let items = data.as_array().map(Vec::as_slice).unwrap_or_default();
    items
        .iter()
        .filter(|o| o.get("hidden").and_then(Value::as_bool) != Some(true))
        .filter_map(|o| {
            let id = o
                .get("model")
                .or_else(|| o.get("id"))
                .and_then(Value::as_str)?
                .to_string();
            let name = o.get("displayName").and_then(Value::as_str).unwrap_or(&id);
            let efforts = o
                .get("supportedReasoningEfforts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|e| e.get("reasoningEffort").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            Some(AgentModel {
                name: spaced_variant(name),
                default: o.get("isDefault").and_then(Value::as_bool) == Some(true),
                efforts,
                id,
                provider: String::new(),
            })
        })
        .collect()
}

/// The models an ACP session opened with (`session/new` or
/// `session/load`'s answer, or a `config_option_update`'s
/// `configOptions`): the values of its `model` option (groups
/// flattened), else the older `models.availableModels`. Empty when it
/// lists none.
pub fn acp_models(opened: &Value) -> Vec<AgentModel> {
    fn walk(options: &[Value], out: &mut Vec<AgentModel>) {
        for o in options {
            if let Some(inner) = o.get("options").and_then(Value::as_array) {
                walk(inner, out);
                continue;
            }
            let Some(id) = o.get("value").and_then(Value::as_str) else {
                continue;
            };
            push(out, id, o.get("name").and_then(Value::as_str));
        }
    }
    fn push(out: &mut Vec<AgentModel>, id: &str, name: Option<&str>) {
        if id.is_empty() || out.iter().any(|m| m.id == id) {
            return;
        }
        out.push(AgentModel {
            id: id.to_string(),
            name: name.filter(|n| !n.is_empty()).unwrap_or(id).to_string(),
            provider: String::new(),
            efforts: Vec::new(),
            default: false,
        });
    }
    let opts = opened.get("configOptions").unwrap_or(opened);
    let mut out = Vec::new();
    if let Some(model) = opts.as_array().and_then(|a| {
        a.iter()
            .find(|o| o.get("id").and_then(Value::as_str) == Some("model"))
    }) && let Some(options) = model.get("options").and_then(Value::as_array)
    {
        walk(options, &mut out);
    }
    if out.is_empty()
        && let Some(list) = opened
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
    {
        for m in list {
            if let Some(id) = m.get("modelId").and_then(Value::as_str) {
                push(&mut out, id, m.get("name").and_then(Value::as_str));
            }
        }
    }
    out
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// "GPT-6.3-Astra" → "GPT-6.3 Astra": a dash between a version and a
/// capitalised word becomes a space ("GPT-5.3-Codex" too).
fn spaced_variant(name: &str) -> String {
    let c: Vec<char> = name.chars().collect();
    c.iter()
        .enumerate()
        .map(|(i, &ch)| {
            let between = ch == '-'
                && i > 0
                && c[i - 1].is_ascii_digit()
                && c.get(i + 1).is_some_and(|n| n.is_uppercase());
            if between { ' ' } else { ch }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_resolves_aliases_and_marks_the_default() {
        let list = json!([
            {"value": "default", "resolvedModel": "claude-opus-5-6", "displayName": "Default (recommended)"},
            {"value": "opus", "resolvedModel": "claude-opus-5-6", "displayName": "Opus 5.6",
             "supportedEffortLevels": ["low", "high"]},
            {"value": "claude-opus-5-5", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5", "overflow": true},
            {"value": "claude-opus-5-6", "resolvedModel": "claude-opus-5-6", "displayName": "Opus 5.6"},
        ]);
        let m = claude_models(&list);
        assert_eq!(
            m.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["claude-opus-5-6", "claude-opus-5-5"]
        );
        assert_eq!(m[0].name, "Opus 5.6");
        assert!(m[0].default && !m[1].default);
        assert_eq!(m[0].efforts, ["low", "high"]);
    }

    #[test]
    fn codex_keeps_visible_models_with_efforts() {
        let data = json!([
            {"id": "gpt-6.3-astra", "model": "gpt-6.3-astra", "displayName": "GPT-6.3-Astra", "isDefault": true,
             "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "ultra"}]},
            {"id": "x", "model": "secret", "displayName": "Secret", "hidden": true},
            {"id": "gpt-5.3-codex", "displayName": "GPT-5.3-Codex"},
        ]);
        let m = codex_models(&data);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].name, "GPT-6.3 Astra");
        assert!(m[0].default);
        assert_eq!(m[0].efforts, ["low", "ultra"]);
        assert_eq!(m[1].name, "GPT-5.3 Codex");
    }

    #[test]
    fn acp_reads_config_options_then_the_older_block() {
        let opened = json!({"configOptions": [
            {"id": "mode", "options": [{"value": "agent", "name": "Agent"}]},
            {"id": "model", "currentValue": "a", "options": [
                {"value": "a", "name": "Model A"},
                {"group": "More", "name": "More", "options": [{"value": "b", "name": "Model B"}]},
            ]},
        ]});
        let m = acp_models(&opened);
        assert_eq!(m.len(), 2);
        assert_eq!((m[1].id.as_str(), m[1].name.as_str()), ("b", "Model B"));
        // A bare configOptions list (a config_option_update) reads the same.
        assert_eq!(acp_models(&opened["configOptions"]), m);

        let old = json!({"models": {"currentModelId": "x",
            "availableModels": [{"modelId": "x", "name": "X"}, {"modelId": "y"}]}});
        let m = acp_models(&old);
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].name, "y");
        assert!(acp_models(&json!({})).is_empty());
    }

    /// Against the real CLIs: `cargo test -p burrow-adapter live_probes -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_probes() {
        let c = probe_claude(Command::new("claude")).await.unwrap();
        eprintln!("claude: {c:?}");
        assert!(c.iter().any(|m| m.default));
        let x = probe_codex(Command::new("codex")).await.unwrap();
        eprintln!("codex: {:?}", x.iter().map(|m| &m.name).collect::<Vec<_>>());
        assert!(x.iter().any(|m| m.default));
    }
}
