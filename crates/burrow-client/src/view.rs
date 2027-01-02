//! Pure derivations for the views (SPEC §6). No toolkit types: colours are
//! `0xRRGGBB` + alpha, positions are plain `f32`s.

use std::collections::HashMap;
use std::ops::Range;

use burrow_protocol::palette::{self, ERROR_DARK, ERROR_LIGHT, PENDING_DARK, PENDING_LIGHT};
use burrow_protocol::{Anchor, Thread, ThreadId, ThreadState, Topic, TopicId};

use crate::Model;

// ---------------------------------------------------------------- highlights (§6.3)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HighlightKind {
    /// Muted grey, slow pulse.
    Running,
    /// Muted grey + visible border.
    NeedsInput,
    /// Muted grey + red-ish border.
    Error,
    /// The thread's identity colour.
    Done,
    /// Archived: a faint grey wash, so the passage is still findable
    /// without competing with live branches' colours.
    Archived,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HighlightStyle {
    pub kind: HighlightKind,
    /// Palette key once done.
    pub color: Option<String>,
    /// Done & unread: small dot at the end of the highlight.
    pub dot: bool,
    /// What waits further down the branch, so the way to it shows at
    /// every level (SPEC §6.7). Empty from [`HighlightStyle::for_thread`].
    pub below: Below,
}

/// What waits in a thread's descendants (not the thread itself), archived
/// branches left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Below {
    /// A descendant needs input (a permission or a question).
    pub needs_input: bool,
    /// Done & unread descendants.
    pub unread: usize,
}

impl Below {
    pub fn any(&self) -> bool {
        self.needs_input || self.unread > 0
    }
    /// "needs input below", "2 new below", or "" when nothing waits.
    pub fn label(&self) -> String {
        if self.needs_input {
            "needs input below".into()
        } else if self.unread > 0 {
            format!("{} new below", self.unread)
        } else {
            String::new()
        }
    }
}

/// What waits below `thread`: the cue a parent shows on the branch that
/// leads to it.
pub fn below(model: &Model, thread: &str) -> Below {
    fn walk(model: &Model, thread: &str, out: &mut Below, depth: usize) {
        if depth > 256 {
            return; // cycle guard
        }
        for c in model.children(thread).filter(|c| !c.archived) {
            out.needs_input |= c.state == ThreadState::NeedsInput;
            out.unread += usize::from(c.is_done_unread());
            walk(model, &c.id, out, depth + 1);
        }
    }
    let mut out = Below::default();
    walk(model, thread, &mut out, 0);
    out
}

/// Concrete paint values for a style. The UI maps these onto its
/// highlight API (Rune: `Highlight::bg/.ring`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightPaint {
    /// 0xRRGGBB
    pub fill: u32,
    /// 0..=255
    pub fill_alpha: u8,
    /// Border colour, if any.
    pub ring: Option<u32>,
    /// Animate the fill alpha (running).
    pub pulse: bool,
    /// Underline colour (identity colour at full strength for done).
    pub underline: Option<u32>,
}

impl HighlightStyle {
    pub fn for_thread(t: &Thread) -> Self {
        let kind = match t.state {
            _ if t.archived => HighlightKind::Archived,
            ThreadState::Running => HighlightKind::Running,
            ThreadState::NeedsInput => HighlightKind::NeedsInput,
            ThreadState::Error => HighlightKind::Error,
            ThreadState::Idle if t.color.is_some() => HighlightKind::Done,
            // Idle but never finished (e.g. imported child without colour).
            ThreadState::Idle => HighlightKind::Running,
        };
        Self {
            kind,
            color: t.color.clone(),
            dot: kind == HighlightKind::Done && t.unread,
            below: Below::default(),
        }
    }

    /// [`Self::for_thread`] plus what waits below it.
    pub fn in_model(model: &Model, t: &Thread) -> Self {
        Self {
            below: if t.archived {
                Below::default()
            } else {
                below(model, &t.id)
            },
            ..Self::for_thread(t)
        }
    }

    pub fn paint(&self, dark: bool) -> HighlightPaint {
        let grey = if dark { PENDING_DARK } else { PENDING_LIGHT };
        match self.kind {
            HighlightKind::Running => HighlightPaint {
                fill: grey,
                fill_alpha: 0x38,
                ring: None,
                pulse: true,
                underline: Some(grey),
            },
            HighlightKind::NeedsInput => HighlightPaint {
                fill: grey,
                fill_alpha: 0x38,
                ring: Some(grey),
                pulse: false,
                underline: None,
            },
            HighlightKind::Error => HighlightPaint {
                fill: grey,
                fill_alpha: 0x38,
                ring: Some(if dark { ERROR_DARK } else { ERROR_LIGHT }),
                pulse: false,
                underline: None,
            },
            HighlightKind::Archived => HighlightPaint {
                fill: grey,
                fill_alpha: if dark { 0x1C } else { 0x18 },
                ring: None,
                pulse: false,
                underline: None,
            },
            HighlightKind::Done => {
                let c = self
                    .color
                    .as_deref()
                    .and_then(palette::swatch)
                    .map(|s| if dark { s.dark } else { s.light })
                    .unwrap_or(grey);
                HighlightPaint {
                    fill: c,
                    fill_alpha: if dark { 0x40 } else { 0x33 },
                    ring: None,
                    pulse: false,
                    underline: Some(c),
                }
            }
        }
    }
}

/// Identity colour of a thread as `0xRRGGBB`, if it has one.
pub fn thread_rgb(t: &Thread, dark: bool) -> Option<u32> {
    t.color
        .as_deref()
        .and_then(palette::swatch)
        .map(|s| if dark { s.dark } else { s.light })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HighlightSpan {
    pub child_id: ThreadId,
    /// Byte offsets into the message's markdown.
    pub start: usize,
    pub end: usize,
    pub style: HighlightStyle,
}

/// Highlights in `thread`'s transcript, keyed by message uuid, sorted by start.
pub fn highlights(model: &Model, thread: &str) -> HashMap<String, Vec<HighlightSpan>> {
    let mut out: HashMap<String, Vec<HighlightSpan>> = HashMap::new();
    for c in model.children(thread) {
        let Some(a) = c.anchor.as_ref().filter(|a| !a.checkpoint) else {
            continue;
        };
        out.entry(a.message_uuid.clone())
            .or_default()
            .push(HighlightSpan {
                child_id: c.id.clone(),
                start: a.start,
                end: a.end,
                style: HighlightStyle::in_model(model, c),
            });
    }
    for v in out.values_mut() {
        v.sort_by_key(|h| h.start);
    }
    out
}

/// Which child's highlight covers `offset` in a message (click hit-test).
pub fn highlight_at(
    model: &Model,
    thread: &str,
    message_uuid: &str,
    offset: usize,
) -> Option<ThreadId> {
    model
        .children(thread)
        .find(|c| {
            c.anchor.as_ref().is_some_and(|a| {
                !a.checkpoint
                    && a.message_uuid == message_uuid
                    && a.start <= offset
                    && offset < a.end
            })
        })
        .map(|c| c.id.clone())
}

// ---------------------------------------------------------------- models and effort

/// A model the picker offers: Claude Code's `--model` takes the full id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelChoice {
    pub id: &'static str,
    pub family: &'static str,
    pub version: &'static str,
}

const fn m(id: &'static str, family: &'static str, version: &'static str) -> ModelChoice {
    ModelChoice {
        id,
        family,
        version,
    }
}

/// Newest first within each family; families from most to least capable.
pub const MODELS: &[ModelChoice] = &[
    m("claude-fable-5-2", "Fable", "5.2"),
    m("claude-fable-5-1", "Fable", "5.1"),
    m("claude-fable-5", "Fable", "5"),
    m("claude-opus-5-6", "Opus", "5.6"),
    m("claude-opus-5-5", "Opus", "5.5"),
    m("claude-opus-5", "Opus", "5"),
    m("claude-opus-4-8", "Opus", "4.8"),
    m("claude-opus-4-7", "Opus", "4.7"),
    m("claude-opus-4-6", "Opus", "4.6"),
    m("claude-sonnet-5-6", "Sonnet", "5.6"),
    m("claude-sonnet-5-5", "Sonnet", "5.5"),
    m("claude-sonnet-5", "Sonnet", "5"),
    m("claude-sonnet-4-6", "Sonnet", "4.6"),
    m("claude-haiku-5-5", "Haiku", "5.5"),
    m("claude-haiku-4-5", "Haiku", "4.5"),
];

/// Model families, newest first, with Claude Code's alias for each one's
/// latest model (`--model opus`).
pub const MODEL_FAMILIES: &[(&str, &str)] = &[
    ("Fable", "fable"),
    ("Opus", "opus"),
    ("Sonnet", "sonnet"),
    ("Haiku", "haiku"),
];

/// Effort levels Claude Code accepts (`--effort`): (value, label).
pub const EFFORTS: &[(&str, &str)] = &[
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra high"),
    ("max", "Max"),
];

/// Models GitHub Copilot offers, as (id, label): the ids its
/// `session/set_config_option` takes, in the order Copilot CLI 1.0.109
/// listed them. Which ones an account may use depends on its plan.
pub const COPILOT_MODELS: &[(&str, &str)] = &[
    ("auto", "Auto"),
    ("claude-sonnet-5.5", "Claude Sonnet 5.5"),
    ("claude-fable-5.2", "Claude Fable 5.2"),
    ("claude-opus-5.5", "Claude Opus 5.5"),
    ("claude-haiku-5.5", "Claude Haiku 5.5"),
    ("gpt-6.2-sol", "GPT-6.2 Sol"),
    ("gpt-6.2-astra", "GPT-6.2 Astra"),
    ("gpt-6.1-terra", "GPT-6.1 Terra"),
    ("gpt-6-luna", "GPT-6 Luna"),
    ("gpt-5.3-codex", "GPT-5.3-Codex"),
    ("gemini-4-argon", "Gemini 4 Argon"),
    ("gemini-3.8-flash", "Gemini 3.8 Flash"),
    ("mai-code-2", "MAI Code 2"),
    ("mai-code-2-flash", "MAI Code 2 Flash"),
];

/// Models Codex offers, as (id, label): the ids its `turn/start` takes,
/// as Codex CLI 0.177's `model/list` gave them (its default first, then
/// newest first). Which ones an account may use depends on its plan.
pub const CODEX_MODELS: &[(&str, &str)] = &[
    ("gpt-6.2-sol", "GPT-6.2 Sol"),
    ("gpt-6.3-astra", "GPT-6.3 Astra"),
    ("gpt-6.2-astra", "GPT-6.2 Astra"),
    ("gpt-6.1-terra", "GPT-6.1 Terra"),
    ("gpt-6.1-sol", "GPT-6.1 Sol"),
    ("gpt-6-astra", "GPT-6 Astra"),
    ("gpt-6-sol", "GPT-6 Sol"),
    ("gpt-6-luna", "GPT-6 Luna"),
    ("gpt-5.6-luna", "GPT-5.6 Luna"),
];

/// Models Antigravity offers, as (id, label): the values of its `model`
/// option, in the order Antigravity CLI 1.5.21 listed them (its default
/// first). The thinking level is the effort, set apart. Which ones an
/// account may use depends on its plan.
pub const ANTIGRAVITY_MODELS: &[(&str, &str)] = &[
    ("gemini-4-neon", "Gemini 4 Neon"),
    ("gemini-4-carbon", "Gemini 4 Carbon"),
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
    ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"),
    ("gemini-pro-orchestrator", "Orchestrator (Carbon)"),
    ("gemini-pro-orchestrator-argon", "Orchestrator (Argon)"),
    ("claude-opus-5-5", "Claude Opus 5.5"),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
];

/// Whether `backend` (a thread's, or the `default_backend` setting) is
/// GitHub Copilot.
pub fn is_copilot(backend: &str) -> bool {
    backend == burrow_protocol::backends::COPILOT
}

/// Whether `backend` is Codex.
pub fn is_codex(backend: &str) -> bool {
    backend == burrow_protocol::backends::CODEX
}

/// Whether `backend` is Google Antigravity.
pub fn is_antigravity(backend: &str) -> bool {
    backend == burrow_protocol::backends::ANTIGRAVITY
}

/// Whether `backend` is OpenCode.
pub fn is_opencode(backend: &str) -> bool {
    backend == burrow_protocol::backends::OPENCODE
}

/// Whether `backend` is Claude Code (any other name is too: threads from
/// before backends had one).
pub fn is_claude(backend: &str) -> bool {
    !is_copilot(backend) && !is_codex(backend) && !is_antigravity(backend) && !is_opencode(backend)
}

/// The models `backend` listed itself (`backends::lists_models`), as the
/// daemon last sent them; empty for the others, and until they arrive.
pub fn listed_models<'a>(m: &'a Model, backend: &str) -> &'a [burrow_protocol::AgentModel] {
    m.agent_models.get(backend).map_or(&[], Vec::as_slice)
}

/// The providers of `models` with how many models each has, in the order
/// the agent lists them.
pub fn providers(models: &[burrow_protocol::AgentModel]) -> Vec<(&str, usize)> {
    let mut out: Vec<(&str, usize)> = Vec::new();
    for m in models {
        match out.iter_mut().find(|(p, _)| *p == m.provider) {
            Some((_, n)) => *n += 1,
            None => out.push((&m.provider, 1)),
        }
    }
    out
}

/// The models matching `query` (every word in the id, name or provider,
/// ignoring case), grouped by provider in the agent's order: at most `cap`
/// of them, and how many more match.
pub fn search_models<'a>(
    models: &'a [burrow_protocol::AgentModel],
    query: &str,
    cap: usize,
) -> (Vec<(&'a str, Vec<&'a burrow_protocol::AgentModel>)>, usize) {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut groups: Vec<(&str, Vec<&burrow_protocol::AgentModel>)> = Vec::new();
    let (mut shown, mut more) = (0, 0);
    for m in models {
        let hay = format!("{} {} {}", m.id, m.name, m.provider).to_lowercase();
        if !words.iter().all(|w| hay.contains(w.as_str())) {
            continue;
        }
        if shown == cap {
            more += 1;
            continue;
        }
        shown += 1;
        match groups.iter_mut().find(|(p, _)| *p == m.provider) {
            Some((_, v)) => v.push(m),
            None => groups.push((&m.provider, vec![m])),
        }
    }
    (groups, more)
}

/// A model's label for a thread on `backend`: a listed model's name
/// (OpenCode's), else [`model_label`].
pub fn model_label_for(m: &Model, backend: &str, id: Option<&str>) -> String {
    let want = id.unwrap_or("").trim();
    if !want.is_empty()
        && let Some(found) = listed_models(m, backend).iter().find(|x| x.id == want)
    {
        return found.name.clone();
    }
    if is_opencode(backend) && !want.is_empty() {
        // Not listed (yet): the model without its provider.
        return want
            .split_once('/')
            .map_or(want, |(_, rest)| rest)
            .to_string();
    }
    model_label(id)
}

/// The models a picker offers for `backend` other than Claude Code (whose
/// picker is by family, [`claude_families`]) and OpenCode, as (id, label):
/// the ones the agent listed itself (docs/MODELS.md), else Burrow's own
/// list from when it was written. `None` for Claude Code.
pub fn agent_models(m: &Model, backend: &str) -> Option<Vec<(String, String)>> {
    let known: &[(&str, &str)] = if is_copilot(backend) {
        COPILOT_MODELS
    } else if is_codex(backend) {
        CODEX_MODELS
    } else if is_antigravity(backend) {
        ANTIGRAVITY_MODELS
    } else {
        return None;
    };
    let listed = listed_models(m, backend);
    Some(if listed.is_empty() {
        known
            .iter()
            .map(|(id, l)| (id.to_string(), l.to_string()))
            .collect()
    } else {
        listed
            .iter()
            .map(|x| (x.id.clone(), x.name.clone()))
            .collect()
    })
}

/// One row of [`model_groups`]: its caption, and (id, short name, full
/// name) per model.
pub type ModelGroup = (String, Vec<(String, String, String)>);

/// `models` in rows by `groups` (caption, id prefix, label prefix taken
/// off for the short name), in the order they first appear; the rest in
/// "Other". `unparen` drops brackets around the short name
/// ("(Neon)" → "Neon").
fn grouped(
    models: &[(String, String)],
    groups: &[(&str, &str, &str)],
    unparen: bool,
) -> Vec<ModelGroup> {
    let mut out: Vec<ModelGroup> = Vec::new();
    for (id, label) in models {
        let (caption, short) = groups
            .iter()
            .find(|(_, prefix, _)| id.starts_with(prefix))
            .map(|(c, _, lp)| (*c, label.strip_prefix(lp).unwrap_or(label)))
            .unwrap_or(("Other", label));
        let short = if unparen {
            short.trim_start_matches('(').trim_end_matches(')')
        } else {
            short
        };
        let item = (id.clone(), short.to_string(), label.clone());
        match out.iter_mut().find(|(c, _)| c == caption) {
            Some((_, items)) => items.push(item),
            None => out.push((caption.to_string(), vec![item])),
        }
    }
    out
}

/// The model rows of a picker for `backend` (Copilot, Codex or
/// Antigravity) from [`agent_models`]: Copilot's by maker with "Auto"
/// first in a row of its own, Codex's one row of GPT models,
/// Antigravity's Gemini, Orchestrator and Claude. Empty for the others.
pub fn model_groups(m: &Model, backend: &str) -> Vec<ModelGroup> {
    let Some(models) = agent_models(m, backend) else {
        return Vec::new();
    };
    if is_copilot(backend) {
        grouped(
            &models,
            &[
                ("", "auto", ""),
                ("Claude", "claude-", "Claude "),
                ("GPT", "gpt-", "GPT-"),
                ("Gemini", "gemini-", "Gemini "),
                ("MAI", "mai-", "MAI "),
            ],
            false,
        )
    } else if is_codex(backend) {
        grouped(&models, &[("GPT", "gpt-", "GPT-")], false)
    } else {
        grouped(
            &models,
            &[
                ("Gemini", "gemini-4", "Gemini "),
                ("Orchestrator", "gemini-pro-orchestrator", "Orchestrator "),
                ("Claude", "claude-", "Claude "),
            ],
            true,
        )
    }
}

/// A row of Claude Code's model picker: a family, Claude Code's alias for
/// its latest model (`opus`), and its versions newest first, as (id,
/// version).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelFamily {
    pub name: String,
    pub alias: String,
    pub versions: Vec<(String, String)>,
}

/// Claude Code's models by family: from the list it gave the daemon (its
/// names read "Opus 5.6"; families in its order), else [`MODELS`].
pub fn claude_families(m: &Model) -> Vec<ModelFamily> {
    let listed = listed_models(m, burrow_protocol::backends::CLAUDE);
    if listed.is_empty() {
        return MODEL_FAMILIES
            .iter()
            .map(|(f, alias)| ModelFamily {
                name: f.to_string(),
                alias: alias.to_string(),
                versions: MODELS
                    .iter()
                    .filter(|c| c.family == *f)
                    .map(|c| (c.id.to_string(), c.version.to_string()))
                    .collect(),
            })
            .collect();
    }
    let mut out: Vec<ModelFamily> = Vec::new();
    for x in listed {
        let (family, version) = match x.name.rsplit_once(' ') {
            Some((f, v)) if v.starts_with(|c: char| c.is_ascii_digit()) => (f, v),
            _ => (x.name.as_str(), ""),
        };
        let version = if version.is_empty() {
            x.name.as_str()
        } else {
            version
        };
        let entry = (x.id.clone(), version.to_string());
        match out.iter_mut().find(|f| f.name == family) {
            Some(f) => f.versions.push(entry),
            None => out.push(ModelFamily {
                name: family.to_string(),
                alias: family.to_lowercase(),
                versions: vec![entry],
            }),
        }
    }
    for f in &mut out {
        f.versions
            .sort_by_key(|v| std::cmp::Reverse(version_key(&v.1)));
    }
    out
}

/// "5.6" → [5, 6], for newest-first ordering.
fn version_key(v: &str) -> Vec<u32> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// An agent's quota use, for the agent and model pickers.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageSummary {
    /// In a few words: "5h 2% · week 17%", by group when the agent has
    /// several ("Gemini 5h 74% · week 51% · Claude & GPT 5h 0% · …").
    pub line: String,
    /// One line per limit with its reset time, then when it was read.
    pub detail: String,
    /// The fullest limit, percent: 90 or more is worth a warning colour.
    pub max_used: f64,
}

/// `backend`'s quota use as the daemon last read it, or None when it
/// doesn't report any. A limit whose reset time has passed since counts
/// as unused.
pub fn usage_summary(m: &Model, backend: &str, now_ms: i64) -> Option<UsageSummary> {
    let u = m.usage.get(backend)?;
    let used = |l: &burrow_protocol::UsageLimit| {
        if l.resets_at.is_some_and(|r| r <= now_ms) {
            0.0
        } else {
            l.used
        }
    };
    let mut parts: Vec<String> = Vec::new();
    let mut detail: Vec<String> = Vec::new();
    let mut group: Option<&str> = None;
    for l in &u.limits {
        let pct = format!("{:.0}%", used(l));
        if group != Some(l.group.as_str()) && !l.group.is_empty() {
            parts.push(format!("{} {} {pct}", l.group, l.window));
        } else {
            parts.push(format!("{} {pct}", l.window));
        }
        group = Some(&l.group);
        let name = if l.group.is_empty() {
            l.window.clone()
        } else {
            format!("{} {}", l.group, l.window)
        };
        let reset = match l.resets_at {
            Some(r) if r > now_ms => format!(", resets in {}", span_words(r - now_ms)),
            Some(_) => " (reset since)".to_string(),
            None => String::new(),
        };
        detail.push(format!("{name}: {pct} used{reset}"));
    }
    let line = if parts.is_empty() {
        u.error.as_deref().map_or_else(
            || "No limits reported".to_string(),
            |e| format!("Usage unknown: {e}"),
        )
    } else {
        parts.join(" · ")
    };
    if u.checked_at > 0 {
        detail.push(format!(
            "Checked {} ago",
            span_words((now_ms - u.checked_at).max(0))
        ));
    }
    if let (Some(e), false) = (&u.error, u.limits.is_empty()) {
        detail.push(format!("Last check failed: {e}"));
    }
    Some(UsageSummary {
        line,
        detail: detail.join("\n"),
        max_used: u.limits.iter().map(used).fold(0.0, f64::max),
    })
}

/// A length of time in words: "under a minute", "45 min", "3 h 20 min",
/// "2 d 4 h".
fn span_words(ms: i64) -> String {
    let mins = ms / 60_000;
    match mins {
        0 => "under a minute".into(),
        m if m < 60 => format!("{m} min"),
        m if m < 24 * 60 => match m % 60 {
            0 => format!("{} h", m / 60),
            r => format!("{} h {r} min", m / 60),
        },
        m => match (m / 60) % 24 {
            0 => format!("{} d", m / (24 * 60)),
            h => format!("{} d {h} h", m / (24 * 60)),
        },
    }
}

/// The backends the daemon runs new sessions on, in the order the
/// composer's pill cycles through them: Claude Code always, the others
/// when the daemon lists their feature.
pub fn offered_backends(m: &Model) -> Vec<&'static str> {
    use burrow_protocol::{backends, features};
    let mut out = vec![backends::CLAUDE];
    if m.has_feature(features::COPILOT) {
        out.push(backends::COPILOT);
    }
    if m.has_feature(features::CODEX) {
        out.push(backends::CODEX);
    }
    if m.has_feature(features::ANTIGRAVITY) {
        out.push(backends::ANTIGRAVITY);
    }
    if m.has_feature(features::OPENCODE) {
        out.push(backends::OPENCODE);
    }
    // Not installed there (a remote host, say): the others only.
    if m.has_feature(features::NO_CLAUDE) && out.len() > 1 {
        out.remove(0);
    }
    out
}

/// The backend after `current` in [`offered_backends`] (the pill's next
/// step), back to the first after the last.
pub fn next_backend(m: &Model, current: &str) -> &'static str {
    let all = offered_backends(m);
    let i = all.iter().position(|b| *b == current);
    all[i.map_or(0, |i| (i + 1) % all.len())]
}

/// The backend a new session gets: the `default_backend` setting, when the
/// daemon offers it, else the first it offers.
pub fn default_backend(m: &Model) -> &'static str {
    use burrow_protocol::{backends, settings};
    let want = m.setting(settings::DEFAULT_BACKEND);
    let offered = offered_backends(m);
    offered
        .iter()
        .copied()
        .find(|b| *b == want)
        .unwrap_or(offered.first().copied().unwrap_or(backends::CLAUDE))
}

/// The backend a new session in `cwd` gets: that of the last session
/// started there (archived ones count, imported ones don't: their agent
/// wasn't picked here), when the daemon still offers it; else
/// [`default_backend`]. For a session started in a `topic` with sessions of
/// its own, that of the last one there, whatever the folder.
pub fn default_backend_for(m: &Model, topic: Option<&str>, cwd: &str) -> &'static str {
    let offered = offered_backends(m);
    topic
        .and_then(|id| {
            m.threads()
                .filter(|t| t.topic.as_deref() == Some(id) && !t.imported)
                .max_by_key(|t| t.created_at)
        })
        .and_then(|t| offered.iter().copied().find(|b| *b == t.backend))
        .unwrap_or_else(|| default_backend_in(m, cwd))
}

fn default_backend_in(m: &Model, cwd: &str) -> &'static str {
    let norm = |p: &str| p.trim().trim_end_matches('/').to_string();
    let cwd = norm(cwd);
    let offered = offered_backends(m);
    m.threads()
        .filter(|t| t.parent_id.is_none() && !t.imported && norm(&t.cwd) == cwd)
        .max_by_key(|t| t.created_at)
        .and_then(|t| offered.iter().copied().find(|b| *b == t.backend))
        .unwrap_or_else(|| default_backend(m))
}

/// The permission mode a new `backend` session gets from Settings (as the
/// daemon picks it): its permissions setting, with Copilot's agent mode;
/// `inherit` for the agent's own default.
pub fn default_permission_mode(m: &Model, backend: &str) -> String {
    use burrow_protocol::{backends, settings};
    let mut d = m.setting(backends::permission_setting(backend)).to_string();
    if backend == backends::COPILOT {
        d = backends::copilot_mode(m.setting(settings::COPILOT_AGENT_MODE), &d);
    }
    if d.is_empty() { "inherit".into() } else { d }
}

/// "Opus 5.5", "Opus (latest)" for the bare alias, "Default model" for none.
pub fn model_label(id: Option<&str>) -> String {
    let id = id.unwrap_or("").trim();
    if id.is_empty() {
        return "Default model".into();
    }
    if let Some(c) = MODELS.iter().find(|c| c.id == id) {
        return format!("{} {}", c.family, c.version);
    }
    if let Some((_, label)) = COPILOT_MODELS
        .iter()
        .chain(CODEX_MODELS)
        .chain(ANTIGRAVITY_MODELS)
        .find(|(m, _)| *m == id)
    {
        return label.to_string();
    }
    if let Some((f, _)) = MODEL_FAMILIES
        .iter()
        .find(|(_, a)| a.eq_ignore_ascii_case(id))
    {
        return format!("{f} (latest)");
    }
    id.to_string()
}

/// The effort levels a session on `backend` takes: Claude Code's
/// [`EFFORTS`], and Codex's `ultra` beyond them.
pub fn efforts(backend: &str) -> &'static [(&'static str, &'static str)] {
    burrow_protocol::backends::efforts(backend)
}

pub fn effort_label(effort: Option<&str>) -> Option<&'static str> {
    let e = effort?;
    efforts(burrow_protocol::backends::CODEX)
        .iter()
        .find(|(v, _)| *v == e)
        .map(|(_, l)| *l)
}

/// The effort levels a thread offers now: [`efforts`], or the ones its
/// model reported where they depend on the model (OpenCode).
pub fn thread_efforts(backend: &str, reported: &[String]) -> Vec<(String, String)> {
    burrow_protocol::backends::thread_efforts(backend, reported)
}

/// The effort levels the composer offers: [`thread_efforts`], where the
/// levels depend on the model and the session has reported none yet (a
/// new session, or one whose agent hasn't run since the daemon started)
/// those the agent listed for `model` (`None`: the one new sessions start
/// on).
pub fn offered_efforts(
    m: &Model,
    backend: &str,
    reported: &[String],
    model: Option<&str>,
) -> Vec<(String, String)> {
    if !reported.is_empty() || !burrow_protocol::backends::efforts_per_model(backend) {
        return thread_efforts(backend, reported);
    }
    let want = model.map(str::trim).filter(|w| !w.is_empty());
    let listed = listed_models(m, backend).iter().find(|x| match want {
        Some(w) => x.id == w,
        None => x.default,
    });
    thread_efforts(backend, listed.map_or(&[][..], |x| x.efforts.as_slice()))
}

// ---------------------------------------------------------------- editing a message

/// Where an edited message goes: a new branch from the end of the turn
/// before it, the original staying as it was (SPEC §6.2c). The branch can
/// then be made the main line (§6.2d).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditTarget {
    /// Fork `parent` at the end of the turn holding `at`.
    Checkpoint { parent: ThreadId, at: String },
    /// The very first prompt of a session: a new session in the same folder.
    NewRoot { cwd: String },
}

/// How editing user message `uuid` of `thread` would go, or `None` when it
/// can't (not a prompt; a passage branch's question, which is tied to its
/// highlight). A branch's first prompt branches again from its parent.
pub fn edit_target(model: &Model, thread: &str, uuid: &str) -> Option<EditTarget> {
    use burrow_protocol::{MessageKind, Role};
    // A prompt shown before its record arrived: nothing to edit yet.
    if uuid.starts_with(crate::SEED) {
        return None;
    }
    let t = model.thread(thread)?;
    let tr = model.transcript(thread)?;
    let i = tr.index_of(uuid)?;
    let msg = &tr.messages()[i];
    if msg.role != Role::User || msg.kind != MessageKind::Text {
        return None;
    }
    let before = tr.messages()[..i]
        .iter()
        .rev()
        .find(|m| m.kind == MessageKind::Text && m.is_anchorable());
    if let Some(prev) = before {
        return Some(EditTarget::Checkpoint {
            parent: thread.to_string(),
            at: prev.uuid.clone(),
        });
    }
    match &t.anchor {
        Some(a) if a.checkpoint => Some(EditTarget::Checkpoint {
            parent: a.parent_id.clone(),
            at: a.message_uuid.clone(),
        }),
        Some(_) => None,
        None => Some(EditTarget::NewRoot { cwd: t.cwd.clone() }),
    }
}

// ---------------------------------------------------------------- main line

/// The checkpoint branch `thread`'s main line goes on in (SPEC §6.2d), if
/// the user made one main and it is still there to show.
pub fn main_branch<'a>(model: &'a Model, thread: &str) -> Option<&'a Thread> {
    let id = model.thread(thread)?.main_branch.as_deref()?;
    model.thread(id).filter(|b| {
        !b.archived
            && b.parent_id.as_deref() == Some(thread)
            && b.anchor
                .as_ref()
                .is_some_and(|a| a.checkpoint && !a.handover)
    })
}

/// What opening `thread` shows: the thread its main line ends in, following
/// the branches made main down from it (itself when there are none).
pub fn main_line(model: &Model, thread: &str) -> ThreadId {
    let mut cur = thread.to_string();
    // Each step goes one level down the tree, so this ends; the cap is for
    // a broken store.
    for _ in 0..64 {
        match main_branch(model, &cur) {
            Some(b) => cur = b.id.clone(),
            None => break,
        }
    }
    cur
}

/// Whether `thread` is its parent's main line.
pub fn is_main(model: &Model, thread: &str) -> bool {
    model
        .thread(thread)
        .and_then(|t| t.parent_id.as_deref())
        .and_then(|p| main_branch(model, p))
        .is_some_and(|b| b.id == thread)
}

/// One part of a main line shown above the branch it goes on in: the
/// turns of `thread` up to the fork, `upto` of its messages (those loaded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earlier {
    pub thread: ThreadId,
    /// How many of its messages come before the fork (all of them while
    /// the transcript is loading: `None`).
    pub upto: Option<usize>,
    /// The record the fork follows, where the branch-point row goes.
    pub after: Option<String>,
    /// The branch that goes on from there (the next part, or `thread`
    /// shown).
    pub next: ThreadId,
}

/// The earlier parts of the main line `thread` is on, top first: for each
/// ancestor whose main line goes on in this branch, its turns up to the
/// fork. Empty unless `thread` is its parent's main line.
pub fn main_earlier(model: &Model, thread: &str) -> Vec<Earlier> {
    let mut out = Vec::new();
    let mut cur = thread.to_string();
    while out.len() < 64 && is_main(model, &cur) {
        let Some(t) = model.thread(&cur) else { break };
        let (Some(parent), Some(a)) = (t.parent_id.clone(), t.anchor.as_ref()) else {
            break;
        };
        // A transcript kept from an earlier visit shows while it reloads.
        let (upto, after) = match model.transcript(&parent) {
            Some(tr) => match checkpoint_after(tr, a) {
                Some(after) => (tr.index_of(&after).map(|i| i + 1), Some(after)),
                // The fork point isn't in it: nothing of it.
                None if tr.loaded => (Some(0), None),
                None => (None, None),
            },
            None => (None, None),
        };
        out.push(Earlier {
            thread: parent.clone(),
            upto,
            after,
            next: cur.clone(),
        });
        cur = parent;
    }
    out.reverse();
    out
}

/// Where the main line `thread` is on starts: the thread whose opening
/// shows it (itself unless it is its parent's main line).
pub fn main_top(model: &Model, thread: &str) -> ThreadId {
    let mut cur = thread.to_string();
    for _ in 0..64 {
        if !is_main(model, &cur) {
            break;
        }
        match model.thread(&cur).and_then(|t| t.parent_id.clone()) {
            Some(p) => cur = p,
            None => break,
        }
    }
    cur
}

/// The first prompt of `thread` after record `after`: what its own
/// continuation from a fork point starts with (the chip of the original
/// line in a main branch).
pub fn prompt_after(model: &Model, thread: &str, after: &str) -> Option<String> {
    use burrow_protocol::{MessageKind, Role};
    let tr = model.transcript(thread)?;
    let i = tr.index_of(after)?;
    tr.messages()[i + 1..]
        .iter()
        .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
        .map(|m| m.markdown.clone())
}

// ---------------------------------------------------------------- transcript items

/// What the conversation draws: messages, with runs of thinking and tool
/// steps folded into one collapsible activity block (like Claude's apps).
/// Items name messages by index, so a list can be kept while the
/// transcript's revision holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// A text message or notice: its index among the transcript's messages.
    Message(usize),
    Activity(Activity),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Activity {
    /// Stable key: the uuid of the first step's message.
    pub key: String,
    /// The messages folded into it (indices). The activity is made from
    /// these alone, so their revisions say when it changes.
    pub messages: Range<usize>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Thinking {
        text: String,
    },
    Tool {
        /// Readable tool name: `mcp__kagi__kagi_search` → `kagi_search`.
        name: String,
        /// The MCP server, for `mcp__<server>__<tool>`.
        server: Option<String>,
        /// What it was called with, whole: the command with its line
        /// breaks, a path, a query. (Only the summary's line of it from a
        /// daemon that sends no more.)
        detail: String,
        /// The files it reads or changes, as the agent names them.
        files: Vec<String>,
        /// Where in its file: the line read from, or of the first change
        /// (once its result is in).
        line: Option<u32>,
        /// Result preview (whitespace collapsed) and whether it failed;
        /// `None` while the tool runs.
        result: Option<(String, bool)>,
    },
}

impl Activity {
    pub fn tool_count(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| matches!(s, Step::Tool { .. }))
            .count()
    }

    /// One line for the collapsed block, e.g. "Used 4 tools · kagi_search, navigate".
    pub fn summary(&self) -> String {
        let mut names: Vec<&str> = Vec::new();
        for s in &self.steps {
            if let Step::Tool { name, .. } = s
                && !names.contains(&name.as_str())
            {
                names.push(name);
            }
        }
        let n = self.tool_count();
        let thought = self
            .steps
            .iter()
            .any(|s| matches!(s, Step::Thinking { .. }));
        match (n, thought) {
            (0, _) => "Thought".into(),
            (n, _) => {
                let shown: Vec<&str> = names.iter().take(3).copied().collect();
                let more = if names.len() > 3 { ", \u{2026}" } else { "" };
                let verb = if thought { "Thought, used" } else { "Used" };
                let tools = if n == 1 {
                    "tool".to_string()
                } else {
                    format!("{n} tools")
                };
                let tools = if n == 1 { format!("1 {tools}") } else { tools };
                format!("{verb} {tools} \u{00b7} {}{more}", shown.join(", "))
            }
        }
    }

    /// The step still running, if any (a tool call without its result).
    pub fn running(&self) -> Option<&Step> {
        self.steps
            .iter()
            .rev()
            .find(|s| matches!(s, Step::Tool { result: None, .. }))
    }
}

/// `mcp__server__tool` → (Some(server), tool); anything else is kept.
pub fn tool_name(raw: &str) -> (Option<String>, String) {
    if let Some(rest) = raw.strip_prefix("mcp__")
        && let Some((server, tool)) = rest.split_once("__")
    {
        return (Some(server.to_string()), tool.to_string());
    }
    (None, raw.to_string())
}

/// The message a reply question's option sends: the option itself, or,
/// when the reply asks several questions with options, the question quoted
/// above it (mirrored in `web/conv.js`).
pub fn reply_choice(
    questions: &[burrow_protocol::ReplyQuestion],
    qi: usize,
    option: &str,
) -> String {
    let several = questions.iter().filter(|q| !q.options.is_empty()).count() > 1;
    match questions.get(qi) {
        Some(q) if several => format!("> {}\n\n{option}", q.title.trim().replace('\n', "\n> ")),
        _ => option.to_string(),
    }
}

/// A command's first line, " …" marking the lines it leaves out.
pub fn first_line(s: &str) -> String {
    let s = s.trim();
    match s.split_once('\n') {
        Some((first, _)) => format!("{} \u{2026}", first.trim_end()),
        None => s.to_string(),
    }
}

/// `path` as seen from the folder `cwd`: below it, without its prefix;
/// anywhere else, whole.
pub fn relative_to(path: &str, cwd: &str) -> String {
    let cwd = cwd.trim_end_matches('/');
    match path.strip_prefix(cwd).and_then(|r| r.strip_prefix('/')) {
        Some(rest) if !cwd.is_empty() && !rest.is_empty() => rest.to_string(),
        _ => path.to_string(),
    }
}

/// Whitespace collapsed to single spaces, cut at `max` characters (the
/// first `max - 1` and an ellipsis). Stops reading once it has cut, so a
/// long tool output costs no more than a short one.
pub fn one_line(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut len = 0;
    let mut gap = false;
    for c in s.chars() {
        if c.is_whitespace() {
            gap = len > 0;
            continue;
        }
        for c in gap.then_some(' ').into_iter().chain([c]) {
            if len == max {
                out.pop();
                out.push('\u{2026}');
                return out;
            }
            out.push(c);
            len += 1;
        }
        gap = false;
    }
    out
}

pub fn transcript_items(messages: &[burrow_protocol::Message]) -> Vec<Item> {
    use burrow_protocol::MessageKind;
    let mut out: Vec<Item> = Vec::new();
    // tool_use_id of each step of the activity being built (None: thinking).
    let mut ids: Vec<Option<String>> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        let (step, id) = match &m.kind {
            MessageKind::Text | MessageKind::Notice => {
                out.push(Item::Message(i));
                ids.clear();
                continue;
            }
            MessageKind::ToolResult {
                tool_use_id,
                is_error,
                line: changed,
            } => {
                // A result fills in its call: by id, else the last open call.
                if let Some(Item::Activity(a)) = out.last_mut() {
                    a.messages.end = i + 1;
                    let pos = ids
                        .iter()
                        .position(|id| id.as_deref() == Some(tool_use_id.as_str()))
                        .or_else(|| {
                            a.steps
                                .iter()
                                .rposition(|s| matches!(s, Step::Tool { result: None, .. }))
                        });
                    if let Some(Step::Tool { result, line, .. }) =
                        pos.and_then(|p| a.steps.get_mut(p))
                    {
                        *line = changed.or(*line);
                        *result = Some((one_line(&m.markdown, 220), *is_error));
                    }
                }
                continue;
            }
            MessageKind::Thinking => (
                Step::Thinking {
                    text: m.markdown.clone(),
                },
                None,
            ),
            MessageKind::ToolUse {
                tool_use_id,
                name,
                detail,
                files,
                line,
            } => {
                let (server, tool) = tool_name(name);
                let detail = detail.clone().unwrap_or_else(|| {
                    m.markdown
                        .strip_prefix(name.as_str())
                        .map(|r| r.strip_prefix(':').unwrap_or(r))
                        .unwrap_or(&m.markdown)
                        .trim()
                        .to_string()
                });
                (
                    Step::Tool {
                        name: tool,
                        server,
                        detail,
                        files: files.clone(),
                        line: *line,
                        result: None,
                    },
                    Some(tool_use_id.clone()),
                )
            }
        };
        match out.last_mut() {
            Some(Item::Activity(a)) => {
                a.steps.push(step);
                a.messages.end = i + 1;
            }
            _ => {
                ids.clear();
                out.push(Item::Activity(Activity {
                    key: m.uuid.clone(),
                    messages: i..i + 1,
                    steps: vec![step],
                }));
            }
        }
        ids.push(id);
    }
    out
}

// ---------------------------------------------------------------- left bar (§6.5)

#[derive(Debug, Clone, PartialEq)]
pub struct TreeNode<'a> {
    pub thread: &'a Thread,
    pub children: Vec<TreeNode<'a>>,
    /// Newest `updated_at` in this subtree.
    pub latest: i64,
    /// Something in this subtree (including itself) is running / needs input.
    pub any_running: bool,
    pub any_needs_input: bool,
    pub unread_descendants: usize,
    /// Something in this subtree (including itself) is pinned.
    pub any_todo: bool,
}

/// Archived itself, or below an archived thread: left out of the left bar,
/// Active, unread counts and the right bar.
pub fn is_archived(model: &Model, t: &Thread) -> bool {
    let mut cur = Some(t);
    for _ in 0..256 {
        let Some(c) = cur else { break };
        if c.archived {
            return true;
        }
        cur = c.parent_id.as_deref().and_then(|p| model.thread(p));
    }
    false
}

fn build_node<'a>(model: &'a Model, t: &'a Thread) -> TreeNode<'a> {
    let mut kids: Vec<&Thread> = model.children(&t.id).filter(|k| !k.archived).collect();
    kids.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let children: Vec<TreeNode> = kids.into_iter().map(|k| build_node(model, k)).collect();
    let any_running = t.state == ThreadState::Running || children.iter().any(|c| c.any_running);
    let any_needs_input =
        t.state == ThreadState::NeedsInput || children.iter().any(|c| c.any_needs_input);
    let unread_descendants = children
        .iter()
        .map(|c| c.unread_descendants + usize::from(c.thread.is_done_unread()))
        .sum();
    let latest = children
        .iter()
        .map(|c| c.latest)
        .fold(t.updated_at, i64::max);
    let any_todo = t.todo || children.iter().any(|c| c.any_todo);
    TreeNode {
        thread: t,
        children,
        latest,
        any_running,
        any_needs_input,
        unread_descendants,
        any_todo,
    }
}

/// One entry per tree (root session): those with something pinned
/// first, then most recently active first.
pub fn trees(model: &Model) -> Vec<TreeNode<'_>> {
    let mut nodes: Vec<TreeNode> = model
        .threads()
        .filter(|t| t.is_root() && !t.archived)
        .map(|r| build_node(model, r))
        .collect();
    nodes.sort_by(|a, b| {
        (b.any_todo, b.latest, b.thread.created_at, &b.thread.id).cmp(&(
            a.any_todo,
            a.latest,
            a.thread.created_at,
            &a.thread.id,
        ))
    });
    nodes
}

pub fn folder_name(cwd: &str) -> String {
    cwd.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(cwd)
        .to_string()
}

/// Marker in the working directory of the Claude desktop app's folder-less
/// chats (`~/.config/Claude/.../scratch-workspaces/<chat>`).
const SCRATCH_MARKER: &str = "/scratch-workspaces/";

/// Pinned in this subtree.
fn todo_count(n: &TreeNode) -> usize {
    usize::from(n.thread.todo) + n.children.iter().map(todo_count).sum::<usize>()
}

impl TreeNode<'_> {
    /// Done & unread threads in this subtree, itself included.
    pub fn unread(&self) -> usize {
        self.unread_descendants + usize::from(self.thread.is_done_unread())
    }

    /// Something in it is running, waits on the user, is unread or is
    /// pinned: it shows however old it is.
    pub fn wants_attention(&self) -> bool {
        self.any_running || self.any_needs_input || self.any_todo || self.unread() > 0
    }
}

/// What a [`TopicGroup`] holds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TopicKind {
    Topic(TopicId),
    /// Sessions under no topic.
    Loose,
    /// Loose sessions started in another app and not continued here: kept
    /// apart, so they don't bury the rest.
    Imported,
}

impl TopicKind {
    /// Names it in element keys and the sets of open groups.
    pub fn key(&self) -> &str {
        match self {
            TopicKind::Topic(id) => id,
            TopicKind::Loose => "loose",
            TopicKind::Imported => "imported",
        }
    }
}

/// A topic and its trees, for the left bar and the overview.
#[derive(Debug, Clone, PartialEq)]
pub struct TopicGroup<'a> {
    pub kind: TopicKind,
    pub name: String,
    /// Most recently active first.
    pub trees: Vec<TreeNode<'a>>,
    /// Newest activity in it, or when the topic was made.
    pub latest: i64,
    pub any_running: bool,
    pub any_needs_input: bool,
    /// Done & unread threads anywhere in it.
    pub unread: usize,
    /// Threads pinned anywhere in it.
    pub todo: usize,
    /// One of the topics the user is in these days.
    pub hot: bool,
    /// Nothing happened in it lately and nothing in it wants attention.
    pub quiet: bool,
}

/// Trees a group shows before "Show all".
pub const TOPIC_TREES: usize = 3;

/// How long without activity makes a topic quiet.
const QUIET_MS: i64 = 14 * 24 * 60 * 60 * 1000;

/// Topics active this recently are hot: this many at most. After some days
/// away the latest few still are.
const HOT_MS: i64 = 3 * 24 * 60 * 60 * 1000;
const HOT_MAX: usize = 6;
const HOT_MIN: usize = 3;

impl<'a> TopicGroup<'a> {
    fn new(kind: TopicKind, name: &str, latest: i64) -> Self {
        TopicGroup {
            kind,
            name: name.into(),
            trees: Vec::new(),
            latest,
            any_running: false,
            any_needs_input: false,
            unread: 0,
            todo: 0,
            hot: false,
            quiet: false,
        }
    }

    fn push(&mut self, tree: TreeNode<'a>) {
        self.latest = self.latest.max(tree.latest);
        self.any_running |= tree.any_running;
        self.any_needs_input |= tree.any_needs_input;
        self.unread += tree.unread();
        self.todo += todo_count(&tree);
        self.trees.push(tree);
    }

    /// The trees to list: the latest few and all that want attention, or
    /// every one (`all`).
    pub fn shown(&self, all: bool) -> impl Iterator<Item = &TreeNode<'a>> {
        self.shown_first(all, TOPIC_TREES)
    }

    /// [`Self::shown`] with the latest `first` instead of the usual few.
    pub fn shown_first(&self, all: bool, first: usize) -> impl Iterator<Item = &TreeNode<'a>> {
        self.trees
            .iter()
            .enumerate()
            .filter(move |(i, t)| all || *i < first || t.wants_attention())
            .map(|(_, t)| t)
    }
}

/// Every topic, most recently active first, with the quiet ones after the
/// rest; then the loose sessions and the imported ones, when there are any.
/// `now`: Unix milliseconds.
pub fn topics(model: &Model, now: i64) -> Vec<TopicGroup<'_>> {
    let mut out: Vec<TopicGroup> = model
        .topics
        .iter()
        .map(|t| TopicGroup::new(TopicKind::Topic(t.id.clone()), &t.name, 0))
        .collect();
    let at: HashMap<&str, usize> = model
        .topics
        .iter()
        .enumerate()
        .map(|(i, t)| (t.id.as_str(), i))
        .collect();
    let mut loose = TopicGroup::new(TopicKind::Loose, "Loose", 0);
    let mut imported = TopicGroup::new(TopicKind::Imported, "Imported", 0);
    let mut nodes = trees(model);
    // By recency alone: what is pinned shows anyway.
    nodes.sort_by_key(|n| std::cmp::Reverse(n.latest));
    for tree in nodes {
        let topic = tree.thread.topic.as_deref().and_then(|id| at.get(id));
        match topic {
            Some(&i) => out[i].push(tree),
            // A colour: it ran a turn here since.
            None if tree.thread.imported
                && tree.thread.color.is_none()
                && tree.children.is_empty()
                && !tree.wants_attention() =>
            {
                imported.push(tree)
            }
            None => loose.push(tree),
        }
    }
    // Being made isn't activity: filing makes topics for old sessions.
    for (g, t) in out.iter_mut().zip(&model.topics) {
        if g.trees.is_empty() {
            g.latest = t.created_at;
        }
        g.quiet = now - g.latest > QUIET_MS && !g.trees.iter().any(TreeNode::wants_attention);
    }
    out.sort_by_key(|g| (g.quiet, std::cmp::Reverse(g.latest)));
    for (i, g) in out.iter_mut().enumerate() {
        let recent = now - g.latest < HOT_MS;
        g.hot = !g.quiet && i < if recent { HOT_MAX } else { HOT_MIN };
    }
    out.extend(
        [loose, imported]
            .into_iter()
            .filter(|g| !g.trees.is_empty()),
    );
    out
}

/// The topic `thread`'s tree is filed under.
pub fn topic_of<'a>(model: &'a Model, thread: &str) -> Option<&'a Topic> {
    let root = model.thread(&model.thread(thread)?.tree_id)?;
    model.topic(root.topic.as_deref()?)
}

/// The sessions that match every word of `query`, under their topics: in
/// each the most recently active first, and the topics by their latest
/// match. `now`: Unix milliseconds.
pub fn search_groups<'a>(model: &'a Model, query: &str, now: i64) -> Vec<TopicGroup<'a>> {
    let mut groups = search_topics(topics(model, now), query);
    groups.retain(|g| !g.trees.is_empty());
    groups.sort_by_key(|g| std::cmp::Reverse(g.trees.iter().map(|t| t.latest).max()));
    groups
}

/// The groups with a tree whose title, topic, folder, or any branch's quote,
/// question or last answer line contains every word of `query`
/// (case-insensitive), each with only its matching trees. A topic whose name
/// matches stays even when it holds nothing.
pub fn search_topics<'a>(groups: Vec<TopicGroup<'a>>, query: &str) -> Vec<TopicGroup<'a>> {
    let words = query_words(query);
    if words.is_empty() {
        return groups;
    }
    groups
        .into_iter()
        .filter_map(|mut g| {
            let name = matches!(g.kind, TopicKind::Topic(_)).then_some(g.name.as_str());
            let named = name.is_some_and(|n| {
                let n = n.to_lowercase();
                words.iter().all(|w| n.contains(w.as_str()))
            });
            let trees = std::mem::take(&mut g.trees);
            g.trees = trees
                .into_iter()
                .filter(|t| tree_matches(t, name, &words))
                .collect();
            (named || !g.trees.is_empty()).then_some(g)
        })
        .collect()
}

fn query_words(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

fn tree_matches(n: &TreeNode, topic: Option<&str>, words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    fn hay(n: &TreeNode, out: &mut String) {
        let t = &n.thread;
        for s in [
            t.title.as_deref(),
            t.question.as_deref(),
            t.anchor.as_ref().map(|a| a.quote.as_str()),
            t.last_answer_line.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            out.push_str(&s.to_lowercase());
            out.push('\n');
        }
        for c in &n.children {
            hay(c, out);
        }
    }
    let mut h = n.thread.cwd.to_lowercase();
    h.push('\n');
    if let Some(name) = topic {
        h.push_str(&name.to_lowercase());
        h.push('\n');
    }
    hay(n, &mut h);
    words.iter().all(|w| h.contains(w.as_str()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Swatch {
    /// State colour (running/needs input/error) before the thread has a colour.
    State(ThreadState),
    Color(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveRow {
    pub thread_id: ThreadId,
    /// Clicking a row opens this thread scrolled to the highlight (§6.5).
    pub open_parent: Option<ThreadId>,
    pub swatch: Swatch,
    pub state: ThreadState,
    pub unread: bool,
    /// A few words of the quote (or the title for roots).
    pub label: String,
    pub tree_title: String,
}

/// Running, needs input, or done & unread — across all trees, newest first.
pub fn active_rows(model: &Model) -> Vec<ActiveRow> {
    let mut v: Vec<&Thread> = model
        .threads()
        .filter(|t| t.is_active() && !is_archived(model, t))
        .collect();
    v.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
    v.into_iter()
        .map(|t| {
            let swatch = match (&t.color, t.state) {
                (Some(c), ThreadState::Idle) => Swatch::Color(c.clone()),
                _ => Swatch::State(t.state),
            };
            let label = match &t.anchor {
                Some(a) if !a.checkpoint && t.title_source.is_derived() => words(&a.quote, 6),
                Some(_) => label(t, 6),
                None => t.title.clone().unwrap_or_default(),
            };
            let tree_title = model
                .thread(&t.tree_id)
                .and_then(|r| r.title.clone())
                .unwrap_or_else(|| "Untitled".into());
            ActiveRow {
                thread_id: t.id.clone(),
                open_parent: t.parent_id.clone(),
                swatch,
                state: t.state,
                unread: t.unread,
                label,
                tree_title,
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadRow {
    pub thread_id: ThreadId,
    /// As in the trees: the title, or a few words of a branch's quote.
    pub label: String,
    /// Where it sits: the folder for a root, the tree's title for a branch.
    pub context: String,
}

/// Where a thread sits, for a row outside the trees: a root's topic, or its
/// folder when it is loose;
/// the tree's title for a branch.
fn context(model: &Model, t: &Thread) -> String {
    if !t.is_root() {
        model
            .thread(&t.tree_id)
            .and_then(|r| r.title.clone())
            .unwrap_or_else(|| "Untitled".into())
    } else if let Some(topic) = topic_of(model, &t.id) {
        topic.name.clone()
    } else if t.cwd.contains(SCRATCH_MARKER) {
        "Scratch chats".into()
    } else {
        folder_name(&t.cwd)
    }
}

fn thread_row(model: &Model, t: &Thread) -> ThreadRow {
    ThreadRow {
        thread_id: t.id.clone(),
        label: label(t, 6),
        context: context(model, t),
    }
}

/// Pinned threads (archived ones aside), oldest first: the left bar lists
/// them above the topics so they can't be pushed out of view.
pub fn todo_rows(model: &Model) -> Vec<ThreadRow> {
    let mut v: Vec<&Thread> = model
        .threads()
        .filter(|t| t.todo && !is_archived(model, t))
        .collect();
    v.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    v.into_iter().map(|t| thread_row(model, t)).collect()
}

/// The threads that wait on the user (archived ones aside), the latest
/// first: one asking for a permission or an answer now, or one whose last
/// reply leaves them something to do ([`Thread::waiting`]), unless a turn
/// runs in it.
pub fn waiting(model: &Model) -> Vec<&Thread> {
    let mut v: Vec<&Thread> = model
        .threads()
        .filter(|t| {
            t.state == ThreadState::NeedsInput
                || (t.waiting.is_some() && !t.state.is_busy())
        })
        .filter(|t| !is_archived(model, t))
        .collect();
    v.sort_by(|a, b| (b.updated_at, &b.id).cmp(&(a.updated_at, &a.id)));
    v
}

/// Where a thread sits, for a row outside the trees (see [`ThreadRow`]).
pub fn place(model: &Model, t: &Thread) -> String {
    context(model, t)
}

/// Threads the Recent section lists.
pub const RECENT_THREADS: usize = 5;

/// The threads the user last opened or wrote in, branches on their own,
/// latest first (archived ones aside). They may be pinned or active too.
pub fn recent_rows(model: &Model) -> Vec<ThreadRow> {
    let mut v: Vec<&Thread> = model
        .threads()
        .filter(|t| t.visited_at > 0 && !is_archived(model, t))
        .collect();
    v.sort_by(|a, b| (b.visited_at, &b.id).cmp(&(a.visited_at, &a.id)));
    v.truncate(RECENT_THREADS);
    v.into_iter().map(|t| thread_row(model, t)).collect()
}

/// Threads archived themselves (not those hidden by an archived ancestor),
/// most recently archived first.
pub fn archived_rows(model: &Model) -> Vec<ThreadRow> {
    let mut v: Vec<&Thread> = model.threads().filter(|t| t.archived).collect();
    v.sort_by(|a, b| (b.updated_at, &b.id).cmp(&(a.updated_at, &a.id)));
    v.into_iter().map(|t| thread_row(model, t)).collect()
}

/// How a thread is named in rows, crumbs and trees: by the name its agent
/// or the user gave it (a checkpoint branch with the branch sign); else a
/// branch by a few words of its quote (in quotes), a checkpoint branch by
/// its question (with the branch sign), a root by its title.
pub fn label(t: &Thread, n: usize) -> String {
    if let Some(title) = t
        .title
        .as_deref()
        .filter(|s| !t.title_source.is_derived() && !s.trim().is_empty())
    {
        let w = words(title, n + 1);
        return match &t.anchor {
            Some(a) if a.checkpoint => format!("\u{2442} {w}"),
            _ => w,
        };
    }
    match &t.anchor {
        Some(a) if a.checkpoint => format!(
            "\u{2442} {}",
            words(
                t.question
                    .as_deref()
                    .or(t.title.as_deref())
                    .unwrap_or("checkpoint"),
                n
            )
        ),
        Some(a) => format!("\u{201c}{}\u{201d}", words(&a.quote, n)),
        None => t
            .title
            .as_deref()
            .map(|s| words(s, n + 1))
            .unwrap_or_else(|| "Untitled".into()),
    }
}

/// First `n` words of `s`, with an ellipsis if cut.
pub fn words(s: &str, n: usize) -> String {
    let w: Vec<&str> = s.split_whitespace().collect();
    if w.len() <= n {
        w.join(" ")
    } else {
        format!("{}…", w[..n].join(" "))
    }
}

// ---------------------------------------------------------------- navigation cues (§6.7)

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crumb {
    pub thread_id: ThreadId,
    pub label: String,
    pub color: Option<String>,
}

/// Root → … → `thread`.
pub fn breadcrumb(model: &Model, thread: &str) -> Vec<Crumb> {
    let mut out = Vec::new();
    let mut cur = model.thread(thread);
    while let Some(t) = cur {
        let label = label(t, 4);
        out.push(Crumb {
            thread_id: t.id.clone(),
            label,
            color: t.color.clone(),
        });
        cur = t.parent_id.as_deref().and_then(|p| model.thread(p));
        if out.len() > 256 {
            break; // cycle guard
        }
    }
    out.reverse();
    out
}

/// Done & unread threads below `thread` (for the Up button badge).
pub fn unread_descendants(model: &Model, thread: &str) -> usize {
    model
        .children(thread)
        .filter(|c| !c.archived)
        .map(|c| usize::from(c.is_done_unread()) + unread_descendants(model, &c.id))
        .sum()
}

/// `(n) Burrow`, n = done & unread threads.
pub fn window_title(model: &Model) -> String {
    let n = model
        .threads()
        .filter(|t| t.is_done_unread() && !is_archived(model, t))
        .count();
    if n == 0 {
        "Burrow".into()
    } else {
        format!("({n}) Burrow")
    }
}

// ---------------------------------------------------------------- right bar (§6.6)

#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub child_id: ThreadId,
    pub message_uuid: String,
    pub style: HighlightStyle,
    /// The branch's name, else the start of its question.
    pub question: String,
    /// The conclusion's first line once it has one, else the latest answer's.
    pub answer_line: Option<String>,
    /// A checkpoint branch (no highlight; shown at a branch point).
    pub checkpoint: bool,
    /// Marked for this thread (docs/CONCLUSIONS.md).
    pub marked: bool,
    /// Has a conclusion (`Some(true)`: outdated).
    pub concluded: Option<bool>,
    /// Set when the branch runs on a different agent than its parent.
    pub backend: Option<String>,
}

/// Words a card's line keeps of a question with no name yet: a dictated
/// question can run to a page.
pub const CARD_WORDS: usize = 24;

/// What a card says: the branch's name once it has one, else the start of
/// its question (or of its quote).
fn card_text(c: &Thread, a: &Anchor) -> String {
    match c.title.as_deref() {
        Some(t) if !c.title_source.is_derived() && !t.trim().is_empty() => t.to_string(),
        _ => match c.question.as_deref() {
            Some(q) => words(q, CARD_WORDS),
            None => words(&a.quote, 12),
        },
    }
}

/// Cards for the children of `thread`, in document order of their highlights.
/// Highlights whose message isn't in the loaded transcript sort last.
pub fn right_bar_cards(model: &Model, thread: &str) -> Vec<Card> {
    let parent_backend = model.thread(thread).map(|t| t.backend.as_str());
    let tr = model.transcript(thread);
    let mut v: Vec<((usize, usize, i64, String), Card)> = model
        .children(thread)
        .filter(|c| !c.archived)
        .filter_map(|c| {
            let a = c.anchor.as_ref()?;
            let idx = if a.checkpoint {
                tr.and_then(|t| checkpoint_after(t, a))
                    .and_then(|u| tr?.index_of(&u))
                    .unwrap_or(usize::MAX)
            } else {
                tr.and_then(|t| t.index_of(&a.message_uuid))
                    .unwrap_or(usize::MAX)
            };
            Some((
                (
                    idx,
                    if a.checkpoint { usize::MAX } else { a.start },
                    c.created_at,
                    c.id.clone(),
                ),
                Card {
                    child_id: c.id.clone(),
                    message_uuid: a.message_uuid.clone(),
                    style: HighlightStyle::in_model(model, c),
                    question: card_text(c, a),
                    checkpoint: a.checkpoint,
                    answer_line: c
                        .conclusion
                        .as_ref()
                        .and_then(|k| k.text.lines().find(|l| !l.trim().is_empty()))
                        .map(|l| one_line(l, 160))
                        .or_else(|| c.last_answer_line.clone()),
                    marked: c.marked,
                    concluded: c.conclusion.as_ref().map(|k| k.stale),
                    backend: parent_backend
                        .filter(|p| *p != c.backend)
                        .map(|_| c.backend.clone()),
                },
            ))
        })
        .collect();
    v.sort_by(|x, y| x.0.cmp(&y.0));
    v.into_iter().map(|(_, c)| c).collect()
}

/// The message after which a checkpoint branch's marker sits: the last
/// message of the turn its anchor message belongs to.
fn checkpoint_after(tr: &crate::Transcript, a: &burrow_protocol::Anchor) -> Option<String> {
    let turn = tr.message(&a.message_uuid)?.turn;
    tr.messages()
        .iter()
        .rev()
        .find(|m| m.turn == turn)
        .map(|m| m.uuid.clone())
}

/// The replies of `thread` that a checkpoint branch can start after: the
/// last assistant text message of each turn, except a turn still running.
pub fn reply_fork_points(model: &Model, thread: &str) -> std::collections::HashSet<String> {
    use burrow_protocol::{MessageKind, Role};
    let mut out = std::collections::HashSet::new();
    let Some(tr) = model.transcript(thread) else {
        return out;
    };
    let running = model.thread(thread).is_some_and(|t| {
        matches!(
            t.state,
            burrow_protocol::ThreadState::Running | burrow_protocol::ThreadState::NeedsInput
        )
    });
    let msgs = tr.messages();
    let last_turn = msgs.last().map(|m| m.turn);
    let mut seen = std::collections::HashSet::new();
    for m in msgs.iter().rev() {
        if m.role != Role::Assistant
            || m.kind != MessageKind::Text
            || !m.is_anchorable()
            || m.uuid.starts_with(crate::SEED)
            || (running && Some(m.turn) == last_turn)
        {
            continue;
        }
        if seen.insert(m.turn) {
            out.insert(m.uuid.clone());
        }
    }
    out
}

/// Checkpoint branches of `thread`, grouped by the message after which
/// their branch point is drawn (SPEC addition: "checkpoints"). Children whose
/// anchor message isn't in the loaded transcript are keyed by `""` (draw
/// them at the end). Each group is in creation order.
pub fn checkpoints(model: &Model, thread: &str) -> HashMap<String, Vec<Thread>> {
    let tr = model.transcript(thread);
    let mut kids: Vec<&Thread> = model
        .children(thread)
        .filter(|c| c.anchor.as_ref().is_some_and(|a| a.checkpoint))
        .collect();
    kids.sort_by_key(|k| (k.created_at, k.id.clone()));
    let mut out: HashMap<String, Vec<Thread>> = HashMap::new();
    for k in kids {
        let a = k.anchor.as_ref().unwrap();
        let after = tr.and_then(|t| checkpoint_after(t, a)).unwrap_or_default();
        out.entry(after).or_default().push(k.clone());
    }
    out
}

/// Scroll offset for the right bar so the cards of the highlights nearest the
/// conversation viewport's middle sit around the bar's middle (§6.6).
///
/// * `conv_scroll`, `conv_viewport`: conversation scroll offset and height.
/// * `highlight_ys`: y of each card's highlight in conversation content
///   coordinates, in card order (document order).
/// * `card_centers`: y of each card's centre in bar content coordinates.
/// * `bar_viewport`, `bar_content`: bar height and total content height.
///
/// Interpolates between neighbouring cards so the bar moves smoothly.
pub fn right_bar_offset(
    conv_scroll: f32,
    conv_viewport: f32,
    highlight_ys: &[f32],
    card_centers: &[f32],
    bar_viewport: f32,
    bar_content: f32,
) -> f32 {
    let max = (bar_content - bar_viewport).max(0.0);
    if highlight_ys.is_empty() || highlight_ys.len() != card_centers.len() || max == 0.0 {
        return 0.0;
    }
    let mid = conv_scroll + conv_viewport / 2.0;
    let n = highlight_ys.len();
    let target = if mid <= highlight_ys[0] {
        card_centers[0]
    } else if mid >= highlight_ys[n - 1] {
        card_centers[n - 1]
    } else {
        let i = highlight_ys
            .windows(2)
            .position(|w| w[0] <= mid && mid <= w[1])
            .unwrap_or(0);
        let (y0, y1) = (highlight_ys[i], highlight_ys[i + 1]);
        let t = if y1 > y0 { (mid - y0) / (y1 - y0) } else { 0.0 };
        card_centers[i] + t * (card_centers[i + 1] - card_centers[i])
    };
    (target - bar_viewport / 2.0).clamp(0.0, max)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_folded_step_shows_a_commands_first_line_and_paths_from_its_folder() {
        assert_eq!(super::first_line("  ls -la \n"), "ls -la");
        assert_eq!(
            super::first_line("python3 - <<'PY'\nprint(1)\nPY"),
            "python3 - <<'PY' \u{2026}"
        );
        assert_eq!(
            super::relative_to("/home/me/p/a/b.md", "/home/me/p/"),
            "a/b.md"
        );
        assert_eq!(
            super::relative_to("/home/me/pq/b.md", "/home/me/p"),
            "/home/me/pq/b.md"
        );
        assert_eq!(super::relative_to("/etc/hosts", ""), "/etc/hosts");
        assert_eq!(super::relative_to("/home/me/p", "/home/me/p"), "/home/me/p");
    }

    #[test]
    fn a_reply_choice_quotes_its_question_when_there_are_several() {
        let q = |title: &str, options: &[&str]| burrow_protocol::ReplyQuestion {
            title: title.into(),
            options: options.iter().map(|o| o.to_string()).collect(),
        };
        let one = [q("Which design?", &["Front", "Both"]), q("Bed size?", &[])];
        assert_eq!(reply_choice(&one, 0, "Both"), "Both");
        let two = [
            q("Which design?", &["Front"]),
            q("Tea\nor coffee?", &["Tea"]),
        ];
        assert_eq!(reply_choice(&two, 1, "Tea"), "> Tea\n> or coffee?\n\nTea");
    }

    #[test]
    fn usage_summary_lines() {
        use burrow_protocol::{AgentUsage, ServerEvent, UsageLimit};
        let lim = |group: &str, window: &str, used: f64, resets_at: Option<i64>| UsageLimit {
            group: group.into(),
            window: window.into(),
            used,
            resets_at,
        };
        let mut m = Model::default();
        assert_eq!(usage_summary(&m, "claude", 0), None);
        m.apply_event(&ServerEvent::AgentUsage {
            usage: vec![
                AgentUsage {
                    backend: "claude".into(),
                    checked_at: 1_000,
                    limits: vec![
                        lim("", "5h", 1.9, Some(1_000 + 3_600_000 + 20 * 60_000)),
                        lim("", "week", 17.0, Some(500)),
                    ],
                    error: None,
                },
                AgentUsage {
                    backend: "antigravity".into(),
                    checked_at: 1_000,
                    limits: vec![
                        lim("Gemini", "5h", 74.3, None),
                        lim("Gemini", "week", 51.2, None),
                        lim("Claude & GPT", "5h", 0.0, None),
                    ],
                    error: Some("timed out".into()),
                },
                AgentUsage {
                    backend: "copilot".into(),
                    checked_at: 0,
                    limits: vec![],
                    error: Some("not signed in".into()),
                },
            ],
        });
        let c = usage_summary(&m, "claude", 1_000).unwrap();
        // The week was reset after it was read: unused now.
        assert_eq!(c.line, "5h 2% · week 0%");
        assert_eq!(
            c.detail,
            "5h: 2% used, resets in 1 h 20 min\nweek: 0% used (reset since)\nChecked under a minute ago"
        );
        assert_eq!(c.max_used, 1.9);
        let a = usage_summary(&m, "antigravity", 1_000).unwrap();
        assert_eq!(a.line, "Gemini 5h 74% · week 51% · Claude & GPT 5h 0%");
        assert!(a.detail.ends_with("Last check failed: timed out"));
        assert_eq!(a.max_used, 74.3);
        assert_eq!(
            usage_summary(&m, "copilot", 1_000).unwrap().line,
            "Usage unknown: not signed in"
        );
        assert_eq!(span_words(2 * 86_400_000 + 4 * 3_600_000), "2 d 4 h");
    }
    use super::*;
    use crate::fixtures::*;
    use burrow_protocol::{Role, ServerEvent};

    fn model() -> Model {
        let mut m = Model::new();
        let mut root = thread("root", None);
        root.updated_at = 10;
        let mut a = child("a", "root", "m2", 5, 9, "beta gamma");
        a.color = Some("red".into());
        a.unread = true;
        a.question = Some("why beta?".into());
        let mut b = child("b", "root", "m1", 0, 4, "alpha");
        b.state = ThreadState::Running;
        b.updated_at = 20;
        let mut c = child("c", "a", "x", 0, 1, "deep quote here");
        c.color = Some("blue".into());
        c.unread = true;
        c.updated_at = 5;
        for t in [root, a, b, c] {
            put(&mut m, t);
        }
        m.apply_event(&ServerEvent::Transcript {
            thread: "root".into(),
            messages: vec![
                text("m1", Role::Assistant, "alpha one"),
                text("m2", Role::Assistant, "zero beta gamma"),
            ],
        });
        m
    }

    #[test]
    fn activity_groups_tools_and_thinking() {
        use burrow_protocol::{Message, MessageKind};
        let mk = |uuid: &str, kind: MessageKind, md: &str| Message {
            kind,
            ..text(uuid, Role::Assistant, md)
        };
        let msgs = vec![
            text("u1", Role::User, "find shelly prices"),
            mk("t1", MessageKind::Thinking, "Let me search."),
            mk(
                "c1",
                MessageKind::ToolUse {
                    tool_use_id: "a".into(),
                    name: "mcp__kagi__kagi_search".into(),
                    detail: None,
                    files: Vec::new(),
                    line: None,
                },
                "mcp__kagi__kagi_search: Shelly 1PM kopen",
            ),
            mk(
                "c2",
                MessageKind::ToolUse {
                    tool_use_id: "b".into(),
                    name: "Bash".into(),
                    detail: Some("ls -la\n  | wc".into()),
                    files: Vec::new(),
                    line: None,
                },
                "Bash: ls -la",
            ),
            mk(
                "r2",
                MessageKind::ToolResult {
                    tool_use_id: "b".into(),
                    is_error: true,
                    line: None,
                },
                "no such\n  file",
            ),
            mk(
                "r1",
                MessageKind::ToolResult {
                    tool_use_id: "a".into(),
                    is_error: false,
                    line: None,
                },
                "[\n  {\n    \"count\": 8\n  }\n]",
            ),
            text("a1", Role::Assistant, "Here are prices."),
            mk(
                "c3",
                MessageKind::ToolUse {
                    tool_use_id: "c".into(),
                    name: "Read".into(),
                    detail: None,
                    files: Vec::new(),
                    line: None,
                },
                "Read",
            ),
        ];
        let items = transcript_items(&msgs);
        assert_eq!(items.len(), 4);
        assert_eq!(
            (&items[0], &items[2]),
            (&Item::Message(0), &Item::Message(6))
        );
        let Item::Activity(a) = &items[1] else {
            panic!()
        };
        assert_eq!(a.key, "t1");
        assert_eq!(
            a.messages,
            1..6,
            "the thinking, the calls and their results"
        );
        assert_eq!(a.tool_count(), 2);
        assert_eq!(
            a.steps[1],
            Step::Tool {
                name: "kagi_search".into(),
                server: Some("kagi".into()),
                detail: "Shelly 1PM kopen".into(),
                files: Vec::new(),
                line: None,
                result: Some(("[ { \"count\": 8 } ]".into(), false)),
            },
            "results pair by id and show their content, not a lone bracket"
        );
        assert!(
            matches!(&a.steps[2], Step::Tool { result: Some((r, true)), .. } if r == "no such file")
        );
        assert!(
            matches!(&a.steps[2], Step::Tool { detail, .. } if detail == "ls -la\n  | wc"),
            "the whole command, not the summary's first line"
        );
        assert_eq!(
            a.summary(),
            "Thought, used 2 tools \u{00b7} kagi_search, Bash"
        );
        assert!(a.running().is_none());
        let Item::Activity(b) = &items[3] else {
            panic!()
        };
        assert!(
            b.running().is_some(),
            "a call without a result is still running"
        );
        assert_eq!(b.summary(), "Used 1 tool \u{00b7} Read");
        assert_eq!(b.messages, 7..8);
        assert_eq!(tool_name("Bash"), (None, "Bash".to_string()));
    }

    #[test]
    fn one_line_collapses_and_cuts() {
        // What it does, written the plain way: flatten everything, then cut.
        fn reference(s: &str, max: usize) -> String {
            let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
            if flat.chars().count() <= max {
                flat
            } else {
                let mut out: String = flat.chars().take(max.saturating_sub(1)).collect();
                out.push('\u{2026}');
                out
            }
        }
        let inputs = [
            "",
            "   ",
            "abc",
            "  leading and trailing  ",
            "a\n\n  b\tc",
            "abcd e",
            "abcde",
            "wörld ünïcode  façade",
            "one two three four five six seven",
        ];
        for s in inputs {
            for max in [0, 1, 2, 4, 5, 6, 10, 200, usize::MAX] {
                assert_eq!(one_line(s, max), reference(s, max), "{s:?} cut at {max}");
            }
        }
        let long = "word ".repeat(100_000);
        assert_eq!(one_line(&long, 220), reference(&long, 220));
    }

    #[test]
    fn model_and_effort_labels() {
        assert_eq!(model_label(None), "Default model");
        assert_eq!(model_label(Some("claude-opus-5-5")), "Opus 5.5");
        assert_eq!(model_label(Some("claude-fable-5-2")), "Fable 5.2");
        assert_eq!(model_label(Some("opus")), "Opus (latest)");
        assert_eq!(model_label(Some("some-new-model")), "some-new-model");
        assert_eq!(model_label(Some("gpt-6.1-terra")), "GPT-6.1 Terra");
        let none = crate::Model::default();
        let groups = model_groups(&none, "copilot");
        let captions: Vec<_> = groups.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(captions, ["", "Claude", "GPT", "Gemini", "MAI"]);
        assert_eq!(
            groups[1].1[0],
            (
                "claude-sonnet-5.5".to_string(),
                "Sonnet 5.5".to_string(),
                "Claude Sonnet 5.5".to_string()
            )
        );
        assert_eq!(groups[2].1[0].1, "6.2 Sol");
        assert_eq!(
            groups.iter().map(|(_, v)| v.len()).sum::<usize>(),
            COPILOT_MODELS.len()
        );
        // The default backend follows the setting only when the daemon has
        // Copilot.
        let mut m = crate::Model::default();
        m.settings.push((
            burrow_protocol::settings::DEFAULT_BACKEND.into(),
            "copilot".into(),
        ));
        assert_eq!(default_backend(&m), "claude");
        m.features.push(burrow_protocol::features::COPILOT.into());
        assert_eq!(default_backend(&m), "copilot");
        assert_eq!(effort_label(Some("xhigh")), Some("Extra high"));
        assert_eq!(effort_label(Some("ultra")), Some("Ultra"));
        assert_eq!(effort_label(None), None);
        assert!(efforts("claude").iter().all(|(e, _)| *e != "ultra"));
        assert_eq!(efforts("codex").last(), Some(&("ultra", "Ultra")));
        assert_eq!(
            efforts("antigravity").last(),
            Some(&("xhigh", "Extra high"))
        );
        assert_eq!(
            agent_models(&none, "antigravity").map(|v| v.len()),
            Some(ANTIGRAVITY_MODELS.len())
        );
        let agy = model_groups(&none, "antigravity");
        assert_eq!(
            agy.iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>(),
            ["Gemini", "Orchestrator", "Claude"]
        );
        assert_eq!(
            agy[0].1[0],
            (
                "gemini-4-neon".to_string(),
                "4 Neon".to_string(),
                "Gemini 4 Neon".to_string()
            )
        );
        assert_eq!(agy[1].1[0].1, "Neon");
        assert!(!is_claude("antigravity"));
        assert_eq!(model_label(Some("gemini-4-carbon")), "Gemini 4 Carbon");
        assert_eq!(model_label(Some("gpt-6-luna")), "GPT-6 Luna");
        assert_eq!(model_label(Some("gpt-5.6-luna")), "GPT-5.6 Luna");
        assert_eq!(model_label(Some("gpt-6.3-astra")), "GPT-6.3 Astra");
        let codex = model_groups(&none, "codex");
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].1.len(), CODEX_MODELS.len());
        assert_eq!(
            codex[0].1[0],
            (
                "gpt-6.2-sol".to_string(),
                "6.2 Sol".to_string(),
                "GPT-6.2 Sol".to_string()
            )
        );
        assert!(model_groups(&none, "claude").is_empty());
        assert_eq!(agent_models(&none, "claude"), None);
        assert!(is_claude("claude") && is_claude("") && !is_claude("codex"));
        // Codex follows the setting once the daemon has it; the pill cycles
        // through what it offers.
        m.settings.push((
            burrow_protocol::settings::DEFAULT_BACKEND.into(),
            "codex".into(),
        ));
        m.settings
            .retain(|(k, v)| k != burrow_protocol::settings::DEFAULT_BACKEND || v == "codex");
        assert_eq!(default_backend(&m), "claude");
        assert_eq!(offered_backends(&m), ["claude", "copilot"]);
        assert_eq!(next_backend(&m, "copilot"), "claude");
        m.features.push(burrow_protocol::features::CODEX.into());
        assert_eq!(default_backend(&m), "codex");
        assert_eq!(next_backend(&m, "claude"), "copilot");
        assert_eq!(next_backend(&m, "copilot"), "codex");
        assert_eq!(next_backend(&m, "codex"), "claude");
        m.features
            .push(burrow_protocol::features::ANTIGRAVITY.into());
        assert_eq!(next_backend(&m, "codex"), "antigravity");
        assert_eq!(next_backend(&m, "antigravity"), "claude");
        m.features
            .retain(|f| f != burrow_protocol::features::ANTIGRAVITY);
        m.features
            .retain(|f| f != burrow_protocol::features::COPILOT);
        assert_eq!(next_backend(&m, "claude"), "codex");
        assert_eq!(next_backend(&m, "copilot"), "claude");
        // A host without Claude Code: only what it has, the setting aside.
        m.features.push(burrow_protocol::features::NO_CLAUDE.into());
        m.settings.clear();
        assert_eq!(offered_backends(&m), ["codex"]);
        assert_eq!(default_backend(&m), "codex");
        // ...but never nothing.
        m.features.retain(|f| f != burrow_protocol::features::CODEX);
        assert_eq!(offered_backends(&m), ["claude"]);
        // A folder's new session takes the agent last started there.
        let mut m = Model::new();
        m.features.push(burrow_protocol::features::CODEX.into());
        m.features
            .push(burrow_protocol::features::ANTIGRAVITY.into());
        assert_eq!(default_backend_in(&m, "/w"), "claude");
        let mut agy = thread("r1", None);
        (agy.backend, agy.created_at) = ("antigravity".into(), 2);
        let mut codex = thread("r2", None);
        (codex.backend, codex.created_at) = ("codex".into(), 1);
        let mut branch = thread("b", Some("r2"));
        (branch.backend, branch.created_at) = ("codex".into(), 3);
        let mut imported = thread("r3", None);
        (imported.backend, imported.created_at, imported.imported) = ("codex".into(), 4, true);
        for t in [agy, codex, branch, imported] {
            put(&mut m, t);
        }
        assert_eq!(default_backend_in(&m, "/w/"), "antigravity");
        assert_eq!(default_backend_in(&m, "/elsewhere"), "claude");
        // No longer offered: the usual default.
        m.features
            .retain(|f| f != burrow_protocol::features::ANTIGRAVITY);
        assert_eq!(default_backend_in(&m, "/w"), "claude");
        for (f, alias) in MODEL_FAMILIES {
            assert!(MODELS.iter().any(|m| m.family == *f));
            assert_eq!(model_label(Some(alias)), format!("{f} (latest)"));
        }
    }

    #[test]
    fn pickers_follow_the_models_an_agent_listed() {
        use burrow_protocol::{AgentModel, AgentModels, ServerEvent};
        let am = |id: &str, name: &str| AgentModel {
            id: id.into(),
            name: name.into(),
            provider: String::new(),
            efforts: vec![],
            default: false,
        };
        let mut m = crate::Model::default();
        // Nothing listed yet: Burrow's own lists.
        assert_eq!(claude_families(&m)[0].name, "Fable");
        m.apply_event(&ServerEvent::AgentModels {
            list: AgentModels {
                backend: "claude".into(),
                models: vec![
                    am("claude-opus-5-6", "Opus 5.6"),
                    am("claude-fable-5-2", "Fable 5.2"),
                    am("claude-opus-4-8", "Opus 4.8"),
                    am("claude-opus-5-5", "Opus 5.5"),
                    am("claude-haiku-4-5-20251001", "Haiku 4.5"),
                ],
            },
        });
        let f = claude_families(&m);
        assert_eq!(
            f.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["Opus", "Fable", "Haiku"]
        );
        assert_eq!(f[0].alias, "opus");
        assert_eq!(
            f[0].versions
                .iter()
                .map(|v| v.1.as_str())
                .collect::<Vec<_>>(),
            ["5.6", "5.5", "4.8"]
        );
        assert_eq!(
            model_label_for(&m, "claude", Some("claude-opus-5-6")),
            "Opus 5.6"
        );
        m.apply_event(&ServerEvent::AgentModels {
            list: AgentModels {
                backend: "codex".into(),
                models: vec![
                    am("gpt-7-nova", "GPT-7 Nova"),
                    am("gpt-6.3-astra", "GPT-6.3 Astra"),
                ],
            },
        });
        let codex = model_groups(&m, "codex");
        assert_eq!(codex[0].1.len(), 2);
        assert_eq!(codex[0].1[0].1, "7 Nova");
        // Copilot listed nothing: still Burrow's list.
        assert_eq!(
            agent_models(&m, "copilot").map(|v| v.len()),
            Some(COPILOT_MODELS.len())
        );
    }

    #[test]
    fn a_branch_made_main_opens_in_place_of_its_parent() {
        let mut m = model();
        let turn = |mut msg: burrow_protocol::Message, n| {
            msg.turn = n;
            msg
        };
        m.apply_event(&ServerEvent::Transcript {
            thread: "root".into(),
            messages: vec![
                turn(text("p1", Role::User, "first"), 0),
                turn(text("a1", Role::Assistant, "answer one"), 0),
                turn(text("p2", Role::User, "second"), 1),
                turn(text("a2", Role::Assistant, "answer two"), 1),
            ],
        });
        // An edit of p2 branched from a1.
        let mut k = child("k", "root", "a1", 0, 0, "");
        k.anchor.as_mut().unwrap().checkpoint = true;
        put(&mut m, k);
        assert_eq!(main_line(&m, "root"), "root", "not main yet");
        assert!(main_earlier(&m, "k").is_empty());
        let mut root = m.thread("root").unwrap().clone();
        root.main_branch = Some("k".into());
        put(&mut m, root);
        assert_eq!(main_line(&m, "root"), "k");
        assert!(is_main(&m, "k"));
        assert_eq!(main_top(&m, "k"), "root");
        assert_eq!(
            main_earlier(&m, "k"),
            vec![Earlier {
                thread: "root".into(),
                upto: Some(2),
                after: Some("a1".into()),
                next: "k".into(),
            }],
            "the root's turns up to the fork show above the branch"
        );
        assert_eq!(prompt_after(&m, "root", "a1").as_deref(), Some("second"));
        let mut n = crate::nav::Nav::default();
        assert_eq!(n.open(&m, "root").focus, "k");
        assert_eq!(n.open_exact(&m, "root").focus, "root");
        n.open(&m, "k");
        assert!(
            n.up(&m).is_none(),
            "up from the main line: as from the root"
        );
        // Nested: a branch of k made k's main line.
        let mut j = child("j", "k", "ka", 0, 0, "");
        j.anchor.as_mut().unwrap().checkpoint = true;
        put(&mut m, j);
        let mut k = m.thread("k").unwrap().clone();
        k.main_branch = Some("j".into());
        put(&mut m, k);
        assert_eq!(main_line(&m, "root"), "j");
        assert_eq!(
            main_earlier(&m, "j")
                .iter()
                .map(|e| (e.thread.as_str(), e.upto))
                .collect::<Vec<_>>(),
            [("root", Some(2)), ("k", None)],
            "k's transcript isn't loaded yet"
        );
        // An archived branch isn't shown in its parent's place.
        let mut j = m.thread("j").unwrap().clone();
        j.archived = true;
        put(&mut m, j);
        assert_eq!(main_line(&m, "root"), "k");
        // Nor is a passage branch.
        let mut root = m.thread("root").unwrap().clone();
        root.main_branch = Some("a".into());
        put(&mut m, root);
        assert_eq!(main_line(&m, "root"), "root");
    }

    #[test]
    fn editing_a_prompt_branches_from_the_turn_before() {
        let mut m = model();
        m.apply_event(&ServerEvent::Transcript {
            thread: "root".into(),
            messages: vec![
                text("p1", Role::User, "first"),
                text("a1", Role::Assistant, "answer one"),
                text("p2", Role::User, "second"),
                text("a2", Role::Assistant, "answer two"),
            ],
        });
        assert_eq!(
            edit_target(&m, "root", "p2"),
            Some(EditTarget::Checkpoint {
                parent: "root".into(),
                at: "a1".into()
            })
        );
        assert_eq!(
            edit_target(&m, "root", "p1"),
            Some(EditTarget::NewRoot { cwd: "/w".into() }),
            "the first prompt of a root starts a new session"
        );
        assert_eq!(edit_target(&m, "root", "a1"), None, "only prompts");
        // A checkpoint branch's first prompt: another checkpoint of its parent.
        let mut k = child("k", "root", "a2", 0, 0, "");
        k.anchor.as_mut().unwrap().checkpoint = true;
        put(&mut m, k);
        m.apply_event(&ServerEvent::Transcript {
            thread: "k".into(),
            messages: vec![
                text("kp", Role::User, "next?"),
                text("ka", Role::Assistant, "next."),
                text("kp2", Role::User, "and then?"),
            ],
        });
        assert_eq!(
            edit_target(&m, "k", "kp"),
            Some(EditTarget::Checkpoint {
                parent: "root".into(),
                at: "a2".into()
            })
        );
        // Its later prompts: a checkpoint of its own.
        assert_eq!(
            edit_target(&m, "k", "kp2"),
            Some(EditTarget::Checkpoint {
                parent: "k".into(),
                at: "ka".into()
            })
        );
        // A passage branch's question stays tied to its highlight.
        m.apply_event(&ServerEvent::Transcript {
            thread: "a".into(),
            messages: vec![text("ap", Role::User, "why beta?")],
        });
        assert_eq!(edit_target(&m, "a", "ap"), None);
    }

    #[test]
    fn search_finds_titles_branches_and_folders() {
        let mut m = model();
        let mut other = thread("other", None);
        other.tree_id = "other".into();
        other.cwd = "/home/me/elsewhere/".into();
        other.title = Some("Plan the garden".into());
        other.updated_at = 100;
        put(&mut m, other);
        // Search looks at titles, branch quotes/questions and folders.
        let ids = |q: &str| -> Vec<String> {
            search_groups(&m, q, 0)
                .iter()
                .flat_map(|g| &g.trees)
                .map(|n| n.thread.id.clone())
                .collect()
        };
        assert_eq!(ids("garden"), ["other"]);
        assert_eq!(ids("GARDEN plan"), ["other"]);
        assert_eq!(
            ids("why beta"),
            ["root"],
            "a branch's question finds its tree"
        );
        assert_eq!(ids("elsewhere"), ["other"]);
        assert!(ids("nothing like this").is_empty());
        assert_eq!(ids("  ").len(), 2);
    }

    #[test]
    fn matches_are_grouped_by_topic_and_sorted_by_recency() {
        let mut m = Model::new();
        m.topics = ["house", "garden", "empty beds"]
            .map(|id| Topic {
                id: id.into(),
                name: id.into(),
                created_at: 0,
                named_by: None,
                work: false,
            })
            .to_vec();
        for (id, topic, at) in [
            ("bed a", Some("house"), 10),
            ("bed b", Some("house"), 40),
            ("roof", Some("house"), 90),
            ("bed c", Some("garden"), 50),
            ("bed d", None, 45),
        ] {
            let mut t = root(id, at);
            t.title = Some(id.into());
            t.topic = topic.map(Into::into);
            // A pin doesn't lift a match.
            t.todo = id == "bed a";
            put(&mut m, t);
        }
        let found: Vec<(String, Vec<&str>)> = search_groups(&m, "bed", 100)
            .iter()
            .map(|g| {
                let ids = g.trees.iter().map(|t| m.thread(&t.thread.id).unwrap());
                (g.name.clone(), ids.map(|t| t.id.as_str()).collect())
            })
            .collect();
        // By the latest match: the roof, newer, isn't one. A topic without
        // a matching session isn't a result.
        assert_eq!(
            found,
            [
                ("garden".to_string(), vec!["bed c"]),
                ("Loose".to_string(), vec!["bed d"]),
                ("house".to_string(), vec!["bed b", "bed a"]),
            ]
        );
    }

    #[test]
    fn recent_lists_the_last_threads_opened() {
        let mut m = model();
        assert!(recent_rows(&m).is_empty(), "nothing opened yet");
        for (i, id) in ["x1", "x2", "x3", "x4"].iter().enumerate() {
            let mut t = root(id, 1000);
            t.visited_at = 10 + i as i64;
            put(&mut m, t);
        }
        // A branch has its own row, pinned or not; messages don't count.
        for (id, at) in [("c", 50), ("root", 5)] {
            let mut t = m.thread(id).unwrap().clone();
            t.visited_at = at;
            t.todo = true;
            put(&mut m, t);
        }
        let ids = |m: &Model| -> Vec<String> {
            recent_rows(m).into_iter().map(|r| r.thread_id).collect()
        };
        assert_eq!(ids(&m), ["c", "x4", "x3", "x2", "x1"], "five at most");
        assert_eq!(recent_rows(&m)[0].context, "title root");
        let mut t = m.thread("x4").unwrap().clone();
        t.archived = true;
        put(&mut m, t);
        assert_eq!(ids(&m), ["c", "x3", "x2", "x1", "root"]);
    }

    /// A root of its own tree.
    fn root(id: &str, at: i64) -> Thread {
        let mut t = thread(id, None);
        t.tree_id = id.into();
        t.updated_at = at;
        t
    }

    /// The topics of the last days are hot, six at most; three always are.
    #[test]
    fn hot_topics_are_the_latest() {
        const DAY: i64 = 24 * 60 * 60 * 1000;
        let now = 100 * DAY;
        let names = |ages: &[i64]| -> (Vec<String>, usize) {
            let mut m = Model::new();
            let topics_ = (0..ages.len()).map(|i| Topic {
                id: format!("{i}"),
                name: format!("{i}"),
                created_at: now,
                named_by: None,
                work: false,
            });
            m.apply_event(&ServerEvent::Topics {
                topics: topics_.collect(),
            });
            for (i, age) in ages.iter().enumerate() {
                let mut t = root(&format!("t{i}"), now - age);
                t.topic = Some(format!("{i}"));
                // Wanting attention changes no order.
                t.unread = i == 0;
                m.apply_event(&ServerEvent::ThreadUpdated { thread: t });
            }
            let groups = topics(&m, now);
            let hot = groups.iter().take_while(|g| g.hot).count();
            assert!(groups.iter().skip(hot).all(|g| !g.hot));
            (groups.into_iter().map(|g| g.name).collect(), hot)
        };
        let (order, hot) = names(&[5 * DAY, DAY, 2, 2 * DAY, 4 * DAY]);
        assert_eq!((order.join(""), hot), ("21340".into(), 3));
        assert_eq!(names(&[1, 2, 3, 4, 5, 6, 7, 8]).1, 6);
        assert_eq!(names(&[4 * DAY, 5 * DAY, 6 * DAY, 7 * DAY]).1, 3);
        assert_eq!(names(&[DAY, 20 * DAY, 30 * DAY]).1, 1);
    }

    #[test]
    fn topics_made_for_older_sessions_sort_by_them() {
        const HOUR: i64 = 60 * 60 * 1000;
        let now = 100 * 24 * HOUR;
        let mut m = Model::new();
        let topic = |id: &str, created_at| Topic {
            id: id.into(),
            name: id.to_uppercase(),
            created_at,
            named_by: None,
            work: false,
        };
        // "old" was made last, for a session from before.
        m.apply_event(&ServerEvent::Topics {
            topics: vec![
                topic("new", 0),
                topic("old", now),
                topic("empty", now - HOUR),
            ],
        });
        for (id, at) in [("new", now - 5), ("old", now - 50 * HOUR)] {
            let mut t = root(id, at);
            t.topic = Some(id.into());
            m.apply_event(&ServerEvent::ThreadUpdated { thread: t });
        }
        let order =
            |m: &Model| -> Vec<String> { topics(m, now).iter().map(|g| g.name.clone()).collect() };
        assert_eq!(order(&m), ["NEW", "EMPTY", "OLD"]);
    }

    #[test]
    fn topics_group_trees_whatever_their_folder() {
        const DAY: i64 = 24 * 60 * 60 * 1000;
        let now = 100 * DAY;
        let topic = |id: &str, name: &str| Topic {
            id: id.into(),
            name: name.into(),
            created_at: 0,
            named_by: None,
            work: false,
        };
        let mut m = Model::new();
        m.apply_event(&ServerEvent::Topics {
            topics: vec![
                topic("v", "Voice bot"),
                topic("old", "Taxes"),
                topic("f", "Finances"),
            ],
        });
        let mut add = |id: &str, age: i64, topic: Option<&str>, f: &dyn Fn(&mut Thread)| {
            let mut t = root(id, now - age * DAY);
            t.topic = topic.map(Into::into);
            f(&mut t);
            put(&mut m, t);
        };
        for (id, age) in [("v1", 5), ("v2", 4), ("v3", 3), ("v4", 2)] {
            add(id, age, Some("v"), &|t| {
                t.cwd = format!("/elsewhere/{}", t.id)
            });
        }
        add("v0", 90, Some("v"), &|t| t.unread = true);
        add("f1", 1, Some("f"), &|_| ());
        add("o1", 20, Some("old"), &|_| ());
        add("l1", 1, None, &|_| ());
        add("gone", 2, Some("deleted"), &|_| ());
        add("i1", 0, None, &|t| t.imported = true);
        add("i2", 30, None, &|t| {
            t.imported = true;
            t.unread = true;
        });
        add("i3", 0, Some("f"), &|t| t.imported = true);
        add("i4", 40, None, &|t| {
            t.imported = true;
            t.color = Some("blue".into());
        });

        let gs = topics(&m, now);
        let names: Vec<&str> = gs.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            names,
            ["Finances", "Voice bot", "Taxes", "Loose", "Imported"]
        );
        let ids = |g: &TopicGroup, all: bool| -> Vec<String> {
            g.shown(all).map(|n| n.thread.id.clone()).collect()
        };
        assert_eq!(
            ids(&gs[0], false),
            ["i3", "f1"],
            "filed imports are like any other"
        );
        // The last three, and an old one that is unread.
        assert_eq!(ids(&gs[1], false), ["v4", "v3", "v2", "v0"]);
        assert_eq!(ids(&gs[1], true), ["v4", "v3", "v2", "v1", "v0"]);
        assert_eq!(gs[1].unread, 1);
        assert_eq!(
            gs.iter().map(|g| g.quiet).collect::<Vec<_>>(),
            [false, false, true, false, false]
        );
        assert_eq!(ids(&gs[3], true), ["l1", "gone", "i2", "i4"]);
        assert_eq!(ids(&gs[4], true), ["i1"]);

        // Something to see in it: no longer quiet.
        let mut t = m.thread("o1").unwrap().clone();
        t.todo = true;
        put(&mut m, t);
        assert!(topics(&m, now).iter().all(|g| !g.quiet));
        assert_eq!(topic_of(&m, "o1").unwrap().name, "Taxes");
        assert!(topic_of(&m, "gone").is_none());
    }

    #[test]
    fn a_topics_sessions_start_on_its_last_agent() {
        let mut m = Model::new();
        m.features = vec!["copilot".into()];
        for (id, at, backend, topic) in [
            ("a", 1, "copilot", Some("work")),
            ("b", 2, "claude", None),
            ("c", 3, "claude", Some("home")),
        ] {
            let mut t = root(id, at);
            t.created_at = at;
            t.backend = backend.into();
            t.topic = topic.map(Into::into);
            put(&mut m, t);
        }
        assert_eq!(default_backend_for(&m, Some("work"), "/w"), "copilot");
        assert_eq!(default_backend_for(&m, Some("home"), "/w"), "claude");
        assert_eq!(default_backend_for(&m, Some("empty"), "/w"), "claude");
        assert_eq!(default_backend_for(&m, None, "/w"), "claude");
    }

    #[test]
    fn checkpoint_branches() {
        let mut m = model();
        // Two checkpoints after the turn of m1 (whose last message is m2).
        for (id, at) in [("k1", 1), ("k2", 2)] {
            let mut k = child(id, "root", "m1", 0, 0, "");
            k.anchor.as_mut().unwrap().checkpoint = true;
            k.question = Some(format!("direction {id}"));
            k.created_at = at;
            put(&mut m, k);
        }
        let h = highlights(&m, "root");
        assert!(
            h.values().flatten().all(|s| !s.child_id.starts_with('k')),
            "checkpoints draw no highlight"
        );
        assert_eq!(highlight_at(&m, "root", "m1", 0).as_deref(), Some("b"));
        let cp = checkpoints(&m, "root");
        let ids: Vec<&str> = cp["m2"].iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["k1", "k2"], "after the turn's last message, in order");
        let cards: Vec<String> = right_bar_cards(&m, "root")
            .into_iter()
            .map(|c| c.child_id)
            .collect();
        assert_eq!(cards, ["b", "a", "k1", "k2"]);
        assert_eq!(label(m.thread("k1").unwrap(), 3), "\u{2442} direction k1");
        assert_eq!(
            label(m.thread("a").unwrap(), 3),
            "\u{201c}beta gamma\u{201d}"
        );
    }

    #[test]
    fn cards_say_the_name_else_a_short_question() {
        use burrow_protocol::TitleSource;
        let mut m = model();
        let long = "word ".repeat(200);
        let mut a = m.thread("a").unwrap().clone();
        a.question = Some(long);
        put(&mut m, a.clone());
        let card = |m: &Model| {
            right_bar_cards(m, "root")
                .into_iter()
                .find(|c| c.child_id == "a")
                .unwrap()
                .question
        };
        let q = card(&m);
        assert_eq!(
            q.split_whitespace().count(),
            CARD_WORDS,
            "a dictated question is cut: {q}"
        );
        assert!(q.ends_with('…'));
        a.title = Some("Cheat Sheet Habits".into());
        a.title_source = TitleSource::Generated;
        put(&mut m, a);
        assert_eq!(card(&m), "Cheat Sheet Habits");
    }

    #[test]
    fn a_named_thread_goes_by_its_name() {
        use burrow_protocol::TitleSource;
        let m = model();
        let mut a = m.thread("a").unwrap().clone();
        a.title = Some("Greek Letter Order".into());
        assert_eq!(
            label(&a, 3),
            "\u{201c}beta gamma\u{201d}",
            "derived: the quote"
        );
        a.title_source = TitleSource::Generated;
        assert_eq!(label(&a, 3), "Greek Letter Order");
        a.title_source = TitleSource::User;
        a.anchor.as_mut().unwrap().checkpoint = true;
        assert_eq!(label(&a, 3), "\u{2442} Greek Letter Order");
        let mut root = m.thread("root").unwrap().clone();
        root.title = Some("one two three four five six".into());
        root.title_source = TitleSource::Generated;
        assert_eq!(label(&root, 3), "one two three four…");
    }

    #[test]
    fn reply_fork_points_end_each_finished_turn() {
        use burrow_protocol::Message;
        let mut m = model();
        let at = |uuid: &str, role: Role, turn: u32| Message {
            turn,
            ..text(uuid, role, "x")
        };
        m.apply_event(&ServerEvent::Transcript {
            thread: "root".into(),
            messages: vec![
                at("u1", Role::User, 0),
                at("r1a", Role::Assistant, 0),
                at("r1b", Role::Assistant, 0),
                at("u2", Role::User, 1),
                at("r2", Role::Assistant, 1),
            ],
        });
        let mut got: Vec<String> = reply_fork_points(&m, "root").into_iter().collect();
        got.sort();
        assert_eq!(got, ["r1b", "r2"]);
        let mut t = m.thread("root").unwrap().clone();
        t.state = ThreadState::Running;
        put(&mut m, t);
        let got: Vec<String> = reply_fork_points(&m, "root").into_iter().collect();
        assert_eq!(got, ["r1b"], "not the turn still running");
    }

    #[test]
    fn highlight_styles() {
        let m = model();
        let h = highlights(&m, "root");
        assert_eq!(h["m1"][0].style.kind, HighlightKind::Running);
        assert!(h["m1"][0].style.paint(true).pulse);
        let done = &h["m2"][0].style;
        assert_eq!(done.kind, HighlightKind::Done);
        assert!(done.dot);
        assert_eq!(done.paint(true).fill, palette::swatch("red").unwrap().dark);
        assert_eq!(highlight_at(&m, "root", "m2", 6).as_deref(), Some("a"));
        assert_eq!(highlight_at(&m, "root", "m2", 9), None, "end is exclusive");
    }

    #[test]
    fn what_waits_below_shows_on_the_way_down() {
        // root → a (new) → c (new): a's highlight and card in root carry c.
        let mut m = model();
        let h = highlights(&m, "root");
        let a = &h["m2"][0].style;
        assert!(a.dot, "a itself is new");
        assert_eq!(
            a.below,
            Below {
                needs_input: false,
                unread: 1
            }
        );
        assert_eq!(a.below.label(), "1 new below");
        assert!(!h["m1"][0].style.below.any(), "nothing below b");
        let card = right_bar_cards(&m, "root")
            .into_iter()
            .find(|c| c.child_id == "a");
        assert_eq!(card.unwrap().style.below.unread, 1);

        // Three levels down: c → d needs input; root sees it through a.
        let mut d = child("d", "c", "y", 0, 1, "deeper");
        d.state = ThreadState::NeedsInput;
        put(&mut m, d);
        let b = below(&m, "a");
        assert!(b.needs_input && b.any());
        assert_eq!(b.label(), "needs input below");
        assert!(highlights(&m, "root")["m2"][0].style.below.needs_input);

        // Opening c (read) leaves only d's question below a.
        let mut c = m.thread("c").unwrap().clone();
        c.unread = false;
        put(&mut m, c);
        assert_eq!(
            below(&m, "a"),
            Below {
                needs_input: true,
                unread: 0
            }
        );

        // An archived branch keeps its cues to itself.
        let mut c = m.thread("c").unwrap().clone();
        c.archived = true;
        put(&mut m, c);
        assert!(!below(&m, "a").any());
    }

    #[test]
    fn trees_and_counts() {
        let m = model();
        let t = trees(&m);
        assert_eq!(t.len(), 1);
        assert!(t[0].any_running);
        assert_eq!(t[0].unread_descendants, 2);
        assert_eq!(unread_descendants(&m, "root"), 2);
        assert_eq!(unread_descendants(&m, "a"), 1);
        assert_eq!(window_title(&m), "(2) Burrow");
    }

    #[test]
    fn todo_trees_stay_on_top() {
        // An older session in the same folder, and one in another folder
        // that was active more recently than both.
        let mut m = model();
        let mut old = thread("old", None);
        old.updated_at = 1;
        put(&mut m, old);
        let mut other = thread("other", None);
        other.cwd = "/elsewhere".into();
        other.updated_at = 50;
        put(&mut m, other);
        let ids =
            |m: &Model| -> Vec<String> { trees(m).iter().map(|n| n.thread.id.clone()).collect() };
        assert_eq!(ids(&m), ["other", "root", "old"]);
        assert!(todo_rows(&m).is_empty());

        // Mark the old root and a deep branch of `root`.
        let mut o = m.thread("old").unwrap().clone();
        o.todo = true;
        put(&mut m, o);
        let mut c = m.thread("c").unwrap().clone();
        c.todo = true;
        put(&mut m, c);
        assert_eq!(ids(&m), ["root", "old", "other"]);
        let t = trees(&m);
        assert!(t[0].any_todo && t[1].any_todo && !t[2].any_todo);
        assert_eq!(topics(&m, 0)[0].todo, 2);
        let rows: Vec<(String, String)> = todo_rows(&m)
            .into_iter()
            .map(|r| (r.thread_id, r.context))
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(&("c".into(), "title root".into())));

        // An archived one leaves the list.
        let mut a = m.thread("a").unwrap().clone();
        a.archived = true;
        put(&mut m, a);
        let rows: Vec<String> = todo_rows(&m).into_iter().map(|r| r.thread_id).collect();
        assert_eq!(rows, ["old"]);
    }

    #[test]
    fn archived_threads_leave_the_lists() {
        // Branch `a` (with `c` below it) archived: gone from the tree, Active,
        // the counts and the right bar, listed once under Archived.
        let mut m = model();
        let mut a = m.thread("a").unwrap().clone();
        a.archived = true;
        a.updated_at = 30;
        put(&mut m, a);
        let t = trees(&m);
        let kids: Vec<&str> = t[0].children.iter().map(|n| n.thread.id.as_str()).collect();
        assert_eq!(kids, ["b"]);
        assert_eq!(t[0].unread_descendants, 0);
        assert_eq!(unread_descendants(&m, "root"), 0);
        assert_eq!(window_title(&m), "Burrow");
        let active: Vec<String> = active_rows(&m).into_iter().map(|r| r.thread_id).collect();
        assert_eq!(active, ["b"]);
        let cards: Vec<String> = right_bar_cards(&m, "root")
            .into_iter()
            .map(|c| c.child_id)
            .collect();
        assert_eq!(cards, ["b"]);
        let rows = archived_rows(&m);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].thread_id.as_str(), rows[0].context.as_str()),
            ("a", "title root")
        );
        assert!(is_archived(&m, m.thread("c").unwrap()));
        // Its highlight stays in the parent's text, faintly, with no dot.
        let h = highlights(&m, "root");
        let a = &h["m2"][0].style;
        assert_eq!((a.kind, a.dot), (HighlightKind::Archived, false));
        let p = a.paint(true);
        assert!(p.fill_alpha < 0x20 && p.ring.is_none() && p.underline.is_none() && !p.pulse);

        // The root archived: the whole tree goes.
        let mut root = m.thread("root").unwrap().clone();
        root.archived = true;
        put(&mut m, root);
        assert!(trees(&m).is_empty() && topics(&m, 0).is_empty());
        assert!(active_rows(&m).is_empty());
        assert_eq!(archived_rows(&m).len(), 2);
    }

    #[test]
    fn active_rows_open_the_parent() {
        let m = model();
        let rows = active_rows(&m);
        assert_eq!(
            rows.iter()
                .map(|r| r.thread_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "c", "a"]
        );
        assert_eq!(rows[0].open_parent.as_deref(), Some("root"));
        assert_eq!(rows[0].swatch, Swatch::State(ThreadState::Running));
        assert_eq!(rows[2].swatch, Swatch::Color("red".into()));
        assert_eq!(rows[1].label, "deep quote here");
        assert_eq!(rows[1].tree_title, "title root");
    }

    #[test]
    fn breadcrumb_root_to_leaf() {
        let m = model();
        let b = breadcrumb(&m, "c");
        let labels: Vec<&str> = b.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "title root",
                "\u{201c}beta gamma\u{201d}",
                "\u{201c}deep quote here\u{201d}"
            ]
        );
        assert_eq!(b[1].color.as_deref(), Some("red"));
    }

    #[test]
    fn cards_in_document_order() {
        let m = model();
        let cards = right_bar_cards(&m, "root");
        assert_eq!(
            cards
                .iter()
                .map(|c| c.child_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"]
        );
        assert_eq!(cards[1].question, "why beta?");
        assert_eq!(cards[0].question, "alpha", "falls back to the quote");
    }

    #[test]
    fn right_bar_follows_the_middle() {
        let hl = [100.0, 500.0, 900.0];
        let cards = [50.0, 150.0, 250.0];
        // Bar fits everything: no scrolling.
        assert_eq!(right_bar_offset(0.0, 400.0, &hl, &cards, 400.0, 300.0), 0.0);
        // Middle exactly at the second highlight → its card centred.
        let off = right_bar_offset(300.0, 400.0, &hl, &cards, 100.0, 300.0);
        assert!((off - 100.0).abs() < 1e-3, "{off}");
        // Halfway between 2 and 3 → halfway between their cards.
        let off = right_bar_offset(500.0, 400.0, &hl, &cards, 100.0, 300.0);
        assert!((off - 150.0).abs() < 1e-3, "{off}");
        // Clamped at the ends.
        assert_eq!(
            right_bar_offset(5000.0, 400.0, &hl, &cards, 100.0, 300.0),
            200.0
        );
        assert_eq!(right_bar_offset(0.0, 10.0, &hl, &cards, 100.0, 300.0), 0.0);
    }

    /// OpenCode's levels: the thread's own report first, else what the
    /// probe listed for its model, or for the default model when it has none.
    #[test]
    fn opencode_levels_come_from_the_probe_until_the_session_reports() {
        use burrow_protocol::{AgentModel, AgentModels, ServerEvent, backends};
        let model = |id: &str, efforts: &[&str], default: bool| AgentModel {
            id: id.into(),
            name: id.into(),
            provider: String::new(),
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            default,
        };
        let mut m = Model::new();
        let oc = backends::OPENCODE;
        assert!(offered_efforts(&m, oc, &[], None).is_empty());
        m.apply_event(&ServerEvent::AgentModels {
            list: AgentModels {
                backend: oc.into(),
                models: vec![
                    model("tx/deepseek", &["low", "high", "max"], true),
                    model("tx/glm", &[], false),
                ],
            },
        });
        let values = |l: Vec<(String, String)>| l.into_iter().map(|(v, _)| v).collect::<Vec<_>>();
        assert_eq!(
            values(offered_efforts(&m, oc, &[], None)),
            ["low", "high", "max"]
        );
        assert_eq!(
            values(offered_efforts(&m, oc, &[], Some("tx/deepseek"))),
            ["low", "high", "max"]
        );
        assert!(offered_efforts(&m, oc, &[], Some("tx/glm")).is_empty());
        assert!(offered_efforts(&m, oc, &[], Some("tx/unknown")).is_empty());
        let reported = ["minimal".to_string()];
        assert_eq!(
            values(offered_efforts(&m, oc, &reported, Some("tx/deepseek"))),
            ["minimal"]
        );
        // Other agents keep their own.
        assert_eq!(offered_efforts(&m, backends::CLAUDE, &[], None).len(), 5);
    }

    #[test]
    fn opencode_models_are_listed_searched_and_labelled() {
        use burrow_protocol::{AgentModel, AgentModels, ServerEvent, backends, features};
        let model = |id: &str, name: &str, provider: &str| AgentModel {
            id: id.into(),
            name: name.into(),
            provider: provider.into(),
            efforts: Vec::new(),
            default: false,
        };
        let mut m = Model::new();
        m.features.push(features::OPENCODE.into());
        assert_eq!(offered_backends(&m).last(), Some(&backends::OPENCODE));
        assert!(!is_claude(backends::OPENCODE));
        assert_eq!(
            model_label_for(&m, "opencode", Some("openrouter/anthropic/claude-opus-5")),
            "anthropic/claude-opus-5"
        );
        m.apply_event(&ServerEvent::AgentModels {
            list: AgentModels {
                backend: "opencode".into(),
                models: vec![
                    model(
                        "github-copilot/claude-opus-5.5",
                        "Claude Opus 5.5",
                        "GitHub Copilot",
                    ),
                    model(
                        "openrouter/anthropic/claude-opus-5",
                        "Anthropic: Claude Opus 5",
                        "OpenRouter",
                    ),
                    model(
                        "openrouter/openai/gpt-6-sol",
                        "OpenAI: GPT-6 Sol",
                        "OpenRouter",
                    ),
                ],
            },
        });
        let listed = listed_models(&m, "opencode");
        assert_eq!(
            providers(listed),
            [("GitHub Copilot", 1), ("OpenRouter", 2)]
        );
        let (groups, more) = search_models(listed, "OPUS router", 10);
        assert_eq!(
            (
                groups.len(),
                groups[0].0,
                groups[0].1[0].name.as_str(),
                more
            ),
            (1, "OpenRouter", "Anthropic: Claude Opus 5", 0)
        );
        let (groups, more) = search_models(listed, "", 2);
        assert_eq!(
            (groups.iter().map(|g| g.1.len()).sum::<usize>(), more),
            (2, 1)
        );
        assert_eq!(
            model_label_for(&m, "opencode", Some("openrouter/openai/gpt-6-sol")),
            "OpenAI: GPT-6 Sol"
        );
        assert_eq!(
            model_label_for(&m, "claude", Some("claude-opus-5-5")),
            "Opus 5.5"
        );
        assert!(listed_models(&m, "claude").is_empty());
    }
}
