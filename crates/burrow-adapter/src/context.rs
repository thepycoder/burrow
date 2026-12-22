//! Context window use ([`crate::AgentEvent::ContextUsage`],
//! [`crate::ParsedSession::context`]): the shapes the agents report it in,
//! and the windows of Claude Code's models as its results name them.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use burrow_protocol::ContextUsage;
use serde_json::Value;

fn num(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

/// Tokens in the context after a Claude API call, from its `usage`
/// (stream-json and transcripts alike): what it took in, cached parts
/// included, plus what it wrote. None when it names none.
pub fn claude_used(usage: &Value) -> Option<u64> {
    let used = num(usage, "input_tokens")
        + num(usage, "cache_read_input_tokens")
        + num(usage, "cache_creation_input_tokens")
        + num(usage, "output_tokens");
    (used > 0).then_some(used)
}

/// What a compaction left (Claude Code's `compact_boundary`: `postTokens`
/// in the transcript, `post_tokens` on the stream).
pub fn claude_compacted(record: &Value) -> Option<u64> {
    let meta = record
        .get("compactMetadata")
        .or_else(|| record.get("compact_metadata"))?;
    ["postTokens", "post_tokens"]
        .iter()
        .find_map(|k| meta.get(*k).and_then(Value::as_u64))
        .filter(|n| *n > 0)
}

/// Windows of Claude models seen in results this run, by model id.
static CLAUDE_WINDOWS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

/// The context window of Claude model `model`: 1M for a `[1m]` model,
/// else what a result named for it this run. Transcripts don't keep it.
pub fn claude_window(model: &str) -> Option<u64> {
    if model.ends_with("[1m]") {
        return Some(1_000_000);
    }
    CLAUDE_WINDOWS.lock().unwrap().get(model).copied()
}

/// The window a `result`'s `modelUsage` names for `model` (its entry, or
/// one whose key starts with it, as `claude-opus-5-5[1m]` does), and
/// remembers it for [`claude_window`]. Without a model, the only entry's.
pub fn claude_result_window(model_usage: &Value, model: Option<&str>) -> Option<u64> {
    let map = model_usage.as_object()?;
    let (key, entry) = match model {
        Some(m) => map
            .get_key_value(m)
            .or_else(|| map.iter().find(|(k, _)| k.starts_with(m)))?,
        None if map.len() == 1 => map.iter().next()?,
        None => return None,
    };
    let window = entry.get("contextWindow").and_then(Value::as_u64)?;
    if window == 0 {
        return None;
    }
    let mut known = CLAUDE_WINDOWS.lock().unwrap();
    known.insert(key.clone(), window);
    if let Some(m) = model {
        known.insert(m.to_string(), window);
    }
    Some(window)
}

/// An ACP `session/update` of kind `usage_update` (`used`, `size`), as
/// Copilot, Antigravity and OpenCode send it. None before anything is in
/// the context (Antigravity opens a session with `used: 0`), and for a
/// subagent's session (OpenCode tags those `opencode/child-session`).
pub fn acp_usage(update: &Value) -> Option<ContextUsage> {
    if update.pointer("/_meta/opencode~1child-session").is_some() {
        return None;
    }
    let used = num(update, "used");
    let size = num(update, "size");
    (used > 0).then_some(ContextUsage {
        used,
        window: (size > 0).then_some(size),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_usage_counts_cached_input_and_output() {
        // A haiku turn on 2.1.353's stream-json.
        let u = json!({"input_tokens": 2, "cache_creation_input_tokens": 25147, "cache_read_input_tokens": 11901, "output_tokens": 4, "service_tier": "standard"});
        assert_eq!(claude_used(&u), Some(37054));
        assert_eq!(claude_used(&json!({})), None);
    }

    #[test]
    fn windows_from_results_and_model_ids() {
        assert_eq!(claude_window("claude-opus-5-5[1m]"), Some(1_000_000));
        assert_eq!(claude_window("claude-test-window"), None);
        let mu = json!({"claude-test-window": {"inputTokens": 2, "contextWindow": 200000, "maxOutputTokens": 64000}});
        assert_eq!(
            claude_result_window(&mu, Some("claude-test-window")),
            Some(200000)
        );
        assert_eq!(claude_window("claude-test-window"), Some(200000));
        let mu = json!({"claude-test-big[1m]": {"contextWindow": 1000000}, "claude-haiku-x": {"contextWindow": 200000}});
        assert_eq!(
            claude_result_window(&mu, Some("claude-test-big")),
            Some(1000000)
        );
        assert_eq!(claude_result_window(&mu, None), None);
    }

    #[test]
    fn compaction_leaves_its_post_tokens() {
        let rec = json!({"type": "system", "subtype": "compact_boundary", "compactMetadata": {"trigger": "auto", "preTokens": 371174, "postTokens": 27455}});
        assert_eq!(claude_compacted(&rec), Some(27455));
        assert_eq!(claude_compacted(&json!({"type": "system"})), None);
    }

    #[test]
    fn acp_usage_updates() {
        // Copilot 1.0.118, Antigravity 1.6.1, OpenCode 2.6.7.
        let u = json!({"sessionUpdate": "usage_update", "used": 30216, "size": 872000});
        assert_eq!(
            acp_usage(&u),
            Some(ContextUsage {
                used: 30216,
                window: Some(872000)
            })
        );
        let u = json!({"sessionUpdate": "usage_update", "used": 0, "size": 1048576});
        assert_eq!(acp_usage(&u), None);
        let u = json!({"sessionUpdate": "usage_update", "used": 14661, "size": 1048576, "cost": {"amount": 0.0049, "currency": "USD"}});
        assert_eq!(acp_usage(&u).unwrap().window, Some(1048576));
        let u = json!({"sessionUpdate": "usage_update", "used": 900, "size": 1048576, "_meta": {"opencode/child-session": {"id": "ses_2", "depth": 1}}});
        assert_eq!(acp_usage(&u), None);
    }
}
