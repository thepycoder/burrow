//! How much of each agent's subscription quota is used, as its account
//! reports it (`ServerEvent::AgentUsage`).
//!
//! - Claude: `GET https://api.anthropic.com/api/oauth/usage` with Claude
//!   Code's sign-in (`<config dir>/.credentials.json`), what its `/usage`
//!   shows. Not a documented API.
//! - Codex: the newest `rate_limits` Codex wrote into a rollout (each
//!   turn's `token_count` event), so as of the last Codex turn.
//! - GitHub Copilot: `GET https://api.github.com/copilot_internal/user`
//!   with the GitHub CLI's token (or `COPILOT_GITHUB_TOKEN`, `GH_TOKEN`,
//!   `GITHUB_TOKEN`): the monthly premium requests. Not a documented API.
//! - Antigravity: `agy usage --json`.
//!
//! OpenCode has none: its providers each bill their own way.
//!
//! Every fetch blocks; run them off the async threads.

use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use burrow_protocol::UsageLimit;
use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(20);

/// What one read found: the limits, and when the agent reported them
/// (Unix ms; Codex's are as old as its last turn).
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub limits: Vec<UsageLimit>,
    pub at: i64,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into()
}

fn get_json(url: &str, headers: &[(&str, &str)]) -> Result<Value> {
    let mut req = agent().get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.call().map_err(|e| anyhow!("{e}"))?;
    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| anyhow!("{e}"))?;
    match status {
        200..=299 => serde_json::from_str(&body).context("not JSON"),
        401 | 403 => bail!("sign-in refused (HTTP {status})"),
        _ => bail!("HTTP {status}"),
    }
}

fn iso_ms(v: Option<&Value>) -> Option<i64> {
    let s = v?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// "5h" for 300 minutes, "week" for 10080, else hours or days.
fn window_name(minutes: i64) -> String {
    match minutes {
        10080 => "week".into(),
        m if m % 1440 == 0 && m > 0 => format!("{}d", m / 1440),
        m if m % 60 == 0 && m > 0 => format!("{}h", m / 60),
        m => format!("{m}min"),
    }
}

// ------------------------------------------------------------------ Claude

/// Claude Code's subscription sign-in token, if it has one that hasn't
/// expired (Claude Code renews it when it next runs).
fn claude_token(config_dir: &Path, now_ms: i64) -> Result<String> {
    let path = config_dir.join(".credentials.json");
    let raw = std::fs::read_to_string(&path)
        .map_err(|_| anyhow!("not signed in with a Claude subscription"))?;
    let v: Value = serde_json::from_str(&raw).context("unreadable sign-in file")?;
    let o = v
        .get("claudeAiOauth")
        .ok_or_else(|| anyhow!("not signed in with a Claude subscription"))?;
    if o.get("expiresAt")
        .and_then(Value::as_i64)
        .is_some_and(|e| e <= now_ms)
    {
        bail!("sign-in expired; Claude Code renews it on its next turn");
    }
    o.get("accessToken")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("not signed in with a Claude subscription"))
}

pub fn claude(config_dir: &Path, now_ms: i64) -> Result<Reading> {
    let token = claude_token(config_dir, now_ms)?;
    let v = get_json(
        "https://api.anthropic.com/api/oauth/usage",
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("User-Agent", "burrow"),
        ],
    )?;
    Ok(Reading {
        limits: parse_claude(&v),
        at: now_ms,
    })
}

fn parse_claude(v: &Value) -> Vec<UsageLimit> {
    let mut out = Vec::new();
    for (key, group, window) in [
        ("five_hour", "", "5h"),
        ("seven_day", "", "week"),
        ("seven_day_opus", "Opus", "week"),
        ("seven_day_sonnet", "Sonnet", "week"),
    ] {
        let Some(l) = v.get(key).filter(|l| l.is_object()) else {
            continue;
        };
        let Some(used) = l
            .get("utilization_precise")
            .and_then(Value::as_f64)
            .or_else(|| l.get("utilization").and_then(Value::as_f64))
        else {
            continue;
        };
        out.push(UsageLimit {
            group: group.into(),
            window: window.into(),
            used,
            resets_at: iso_ms(l.get("resets_at")),
        });
    }
    out
}

// ------------------------------------------------------------------- Codex

/// The newest rate limits in Codex's rollouts under `sessions_dir`.
pub fn codex(sessions_dir: &Path) -> Result<Reading> {
    // The newest rollouts first; one Burrow just started may have none yet.
    let mut files = recent_rollouts(sessions_dir);
    files.sort_by_key(|f| std::cmp::Reverse(f.1));
    for (path, _) in files.into_iter().take(20) {
        if let Some(r) = last_rate_limits(&path) {
            return Ok(r);
        }
    }
    bail!("no Codex turn has reported its limits yet")
}

/// Rollouts of the newest three days that have any, with their mtimes.
fn recent_rollouts(sessions_dir: &Path) -> Vec<(PathBuf, std::time::SystemTime)> {
    fn subdirs(d: &Path) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        v.sort();
        v.reverse();
        v
    }
    let mut out = Vec::new();
    let mut days = 0;
    'outer: for y in subdirs(sessions_dir) {
        for m in subdirs(&y) {
            for d in subdirs(&m) {
                let before = out.len();
                for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                    let p = e.path();
                    if p.extension().is_some_and(|x| x == "jsonl")
                        && let Ok(t) = e.metadata().and_then(|m| m.modified())
                    {
                        out.push((p, t));
                    }
                }
                if out.len() > before {
                    days += 1;
                    if days == 3 {
                        break 'outer;
                    }
                }
            }
        }
    }
    out
}

/// The last `rate_limits` of a rollout, read from its end.
fn last_rate_limits(path: &Path) -> Option<Reading> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    // token_count lines come with every turn; the tail has the last one.
    let start = len.saturating_sub(512 * 1024);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut lines: Vec<String> = std::io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| l.contains("\"rate_limits\""))
        .collect();
    while let Some(line) = lines.pop() {
        if let Some(r) = parse_codex_line(&line) {
            return Some(r);
        }
    }
    None
}

fn parse_codex_line(line: &str) -> Option<Reading> {
    let v: Value = serde_json::from_str(line).ok()?;
    let rl = v
        .pointer("/payload/rate_limits")
        .filter(|r| r.is_object())?;
    let mut limits = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(l) = rl.get(key).filter(|l| l.is_object()) else {
            continue;
        };
        let Some(used) = l.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        let window = l
            .get("window_minutes")
            .and_then(Value::as_i64)
            .map_or_else(|| key.to_string(), window_name);
        limits.push(UsageLimit {
            group: String::new(),
            window,
            used,
            resets_at: l.get("resets_at").and_then(Value::as_i64).map(|s| s * 1000),
        });
    }
    if limits.is_empty() {
        return None;
    }
    Some(Reading {
        limits,
        at: iso_ms(v.get("timestamp")).unwrap_or_default(),
    })
}

// ----------------------------------------------------------------- Copilot

/// A GitHub token for the Copilot account: the variables the Copilot CLI
/// reads, then the GitHub CLI's sign-in.
fn github_token() -> Result<String> {
    for k in ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
        if let Some(t) = std::env::var(k).ok().filter(|t| !t.trim().is_empty()) {
            return Ok(t.trim().to_string());
        }
    }
    let out = Command::new("gh")
        .args(["auth", "token"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| anyhow!("needs the GitHub CLI (gh) signed in"))?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || t.is_empty() {
        bail!("needs the GitHub CLI (gh) signed in");
    }
    Ok(t)
}

pub fn copilot(now_ms: i64) -> Result<Reading> {
    let token = github_token()?;
    let v = get_json(
        "https://api.github.com/copilot_internal/user",
        &[
            ("Authorization", &format!("token {token}")),
            ("Accept", "application/json"),
            ("User-Agent", "burrow"),
        ],
    )?;
    let limits = parse_copilot(&v);
    if limits.is_empty() && v.get("quota_snapshots").is_none() {
        bail!("this GitHub account has no Copilot quota");
    }
    Ok(Reading { limits, at: now_ms })
}

fn parse_copilot(v: &Value) -> Vec<UsageLimit> {
    let resets_at = v
        .get("quota_reset_date")
        .and_then(Value::as_str)
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc().timestamp_millis());
    let mut out = Vec::new();
    for (key, group) in [
        ("premium_interactions", "Premium"),
        ("chat", "Chat"),
        ("completions", "Completions"),
    ] {
        let Some(q) = v.pointer(&format!("/quota_snapshots/{key}")) else {
            continue;
        };
        if q.get("unlimited").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(left) = q.get("percent_remaining").and_then(Value::as_f64) else {
            continue;
        };
        out.push(UsageLimit {
            group: group.into(),
            window: "month".into(),
            used: 100.0 - left,
            resets_at,
        });
    }
    out
}

// ------------------------------------------------------------- Antigravity

pub fn antigravity(bin: &Path, extra_env: &[(String, String)], now_ms: i64) -> Result<Reading> {
    let mut child = Command::new(bin)
        .args(["usage", "--json"])
        .envs(extra_env.iter().map(|(k, v)| (k, v)))
        .env("AGY_NO_UPDATE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .current_dir(std::env::temp_dir())
        .spawn()
        .context("starting agy")?;
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("agy usage took too long");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = reader.join().unwrap_or_default();
    let v: Value = serde_json::from_str(out.trim()).context("agy usage: not JSON")?;
    if v.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        let e = v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("agy usage failed");
        bail!("{e}");
    }
    Ok(Reading {
        limits: parse_antigravity(&v),
        at: now_ms,
    })
}

fn parse_antigravity(v: &Value) -> Vec<UsageLimit> {
    let mut out = Vec::new();
    let groups = v
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for g in groups {
        let name = g.get("name").and_then(Value::as_str).unwrap_or_default();
        let name = name
            .strip_suffix(" Models")
            .or_else(|| name.strip_suffix(" models"))
            .unwrap_or(name)
            .replace(" and ", " & ");
        let first = out.len();
        for b in g
            .get("buckets")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let Some(left) = b.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            let window = match b.get("window").and_then(Value::as_str) {
                Some("weekly") => "week".to_string(),
                Some(w) => w.to_string(),
                None => continue,
            };
            out.push(UsageLimit {
                group: name.clone(),
                window,
                used: (1.0 - left) * 100.0,
                resets_at: iso_ms(b.get("reset_time")),
            });
        }
        // The short window first, as for the other agents.
        out[first..].sort_by_key(|l| l.window != "5h");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_usage() {
        let v = json!({
            "five_hour": {"utilization": 2.0, "utilization_precise": 1.9, "resets_at": "2026-12-22T00:50:00+00:00"},
            "seven_day": {"utilization": 17.0, "resets_at": "2026-12-22T19:00:00+00:00"},
            "seven_day_opus": null,
            "extra_usage": {"is_enabled": false}
        });
        let l = parse_claude(&v);
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].window.as_str(), l[0].used), ("5h", 1.9));
        assert_eq!(l[0].resets_at, Some(1_797_900_600_000));
        assert_eq!((l[1].window.as_str(), l[1].used), ("week", 17.0));
    }

    #[test]
    fn claude_sign_in() {
        let d = std::env::temp_dir().join(format!("burrow-usage-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(claude_token(&d, 0).is_err());
        std::fs::write(
            d.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":1000}}"#,
        )
        .unwrap();
        assert_eq!(claude_token(&d, 999).unwrap(), "t");
        assert!(
            claude_token(&d, 1000)
                .unwrap_err()
                .to_string()
                .contains("expired")
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn codex_rollout() {
        let d = std::env::temp_dir().join(format!("burrow-usage-codex-{}", std::process::id()));
        let day = d.join("2026/12/21");
        std::fs::create_dir_all(&day).unwrap();
        let line = |used: f64| {
            json!({"timestamp": "2026-12-21T21:04:00.587Z", "type": "event_msg", "payload": {"type": "token_count", "rate_limits": {
                "primary": {"used_percent": used, "window_minutes": 300, "resets_at": 1797903236},
                "secondary": {"used_percent": 7.0, "window_minutes": 10080, "resets_at": 1798387876}}}})
            .to_string()
        };
        std::fs::write(
            day.join("rollout-a.jsonl"),
            [
                line(20.0),
                line(30.0),
                r#"{"payload":{"rate_limits":null}}"#.into(),
            ]
            .join("\n"),
        )
        .unwrap();
        // Newer, but without limits yet.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(day.join("rollout-b.jsonl"), "{}\n").unwrap();
        let r = codex(&d).unwrap();
        assert_eq!(r.at, 1_797_887_040_587);
        assert_eq!(r.limits.len(), 2);
        assert_eq!(
            (r.limits[0].window.as_str(), r.limits[0].used),
            ("5h", 30.0)
        );
        assert_eq!(r.limits[0].resets_at, Some(1_797_903_236_000));
        assert_eq!(r.limits[1].window, "week");
        std::fs::remove_dir_all(&d).unwrap();
        assert!(codex(&d).is_err());
    }

    #[test]
    fn copilot_quota() {
        let v = json!({
            "quota_reset_date": "2027-01-01",
            "quota_snapshots": {
                "chat": {"unlimited": true, "percent_remaining": 100.0},
                "completions": {"unlimited": true, "percent_remaining": 100.0},
                "premium_interactions": {"unlimited": false, "percent_remaining": 12.5, "entitlement": 300}
            }
        });
        let l = parse_copilot(&v);
        assert_eq!(l.len(), 1);
        assert_eq!(
            (l[0].group.as_str(), l[0].window.as_str(), l[0].used),
            ("Premium", "month", 87.5)
        );
        assert_eq!(l[0].resets_at, Some(1_798_761_600_000));
    }

    #[test]
    fn antigravity_usage() {
        let v = json!({"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": [
            {"name": "Gemini Models", "buckets": [
                {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.49, "reset_time": "2026-12-22T08:00:04Z"},
                {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.25}]},
            {"name": "Claude and GPT models", "buckets": [
                {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 1}]}
        ]}}});
        let l = parse_antigravity(&v);
        assert_eq!(l.len(), 3);
        assert_eq!(
            (l[0].group.as_str(), l[0].window.as_str(), l[0].used),
            ("Gemini", "5h", 75.0)
        );
        assert_eq!(
            (l[1].group.as_str(), l[1].window.as_str()),
            ("Gemini", "week")
        );
        assert!((l[1].used - 51.0).abs() < 1e-9);
        assert_eq!(l[1].resets_at, Some(1_797_926_404_000));
        assert_eq!((l[2].group.as_str(), l[2].used), ("Claude & GPT", 0.0));
    }

    /// Reads the real accounts of whoever runs it:
    /// `cargo test -p burrowd --lib live_usage -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_usage() {
        let now = chrono::Utc::now().timestamp_millis();
        let home = dirs::home_dir().unwrap();
        println!("claude: {:?}", claude(&home.join(".claude"), now));
        println!("codex: {:?}", codex(&home.join(".codex/sessions")));
        println!("copilot: {:?}", copilot(now));
        println!("antigravity: {:?}", antigravity(Path::new("agy"), &[], now));
    }
}
