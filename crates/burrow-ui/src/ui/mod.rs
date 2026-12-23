//! Views. Desktop layout follows SPEC §6.1:
//!
//! ```text
//! ┌ left bar ┬ header: breadcrumb ─ actions ┬ right bar ┐
//! │ ACTIVE   │ [parent pane │] conversation │ cards     │
//! │ TREES    ├──────────────────────────────┤ (synced)  │
//! │ footer   │ composer                     │           │
//! └──────────┴──────────────────────────────┴───────────┘
//! ```
//!
//! Below [`crate::NARROW_W`] (phone, SPEC §6.10) there is no right bar and
//! the left bar is a drawer opened from the header.

mod comments;
mod composer;
mod context;
mod conv;
pub(crate) mod icons;
mod left;
mod menu;
mod overlays;
pub(crate) mod overview;
mod plan;
mod right;
mod tasks;
pub mod theme;
mod trace;

use burrow_client::view::{self, HighlightStyle};
use burrow_protocol::{ClientMsg, ThreadState, backends, palette};
use rune::{Color, Cursor, Cx, El, Tx, col, el, icon, row, text, text_input};
use theme::ty;

use crate::{MenuKind, NARROW_W, State};

pub use conv::{highlight_key, scroll_key};

pub(crate) const LEFT_W: f32 = 260.0;
pub(crate) const RIGHT_W: f32 = 290.0;

pub(crate) fn rgb(c: u32) -> Color {
    rune::color::hex(&format!("#{c:06x}")).unwrap_or(Color {
        r: 0.5,
        g: 0.5,
        b: 0.5,
        a: 1.0,
    })
}

pub(crate) fn swatch_rgb(key: Option<&str>, dark: bool) -> Option<Color> {
    key.and_then(palette::swatch)
        .map(|sw| rgb(if dark { sw.dark } else { sw.light }))
}

pub(crate) fn style_color(style: &HighlightStyle, dark: bool) -> Color {
    rgb(style.paint(dark).fill)
}

pub(crate) fn state_color(state: ThreadState, dark: bool) -> Color {
    match state {
        ThreadState::Error => rgb(if dark {
            palette::ERROR_DARK
        } else {
            palette::ERROR_LIGHT
        }),
        _ => rgb(if dark {
            palette::PENDING_DARK
        } else {
            palette::PENDING_LIGHT
        }),
    }
}

/// Colour of a thread everywhere it appears (dot, card bar, crumb): its
/// identity colour once it has one, else its state colour.
pub(crate) fn thread_color(t: &burrow_protocol::Thread, dark: bool) -> Color {
    match (t.state, view::thread_rgb(t, dark)) {
        (ThreadState::Idle, Some(c)) => rgb(c),
        (s, _) => state_color(s, dark),
    }
}

/// A dot is decoration (screen readers skip it), which also lets Rune redraw
/// a pulsing one on its own, without painting the window again.
pub(crate) fn dot(c: Color, size: f32) -> El {
    el().size(size, size)
        .radius(size / 2.0)
        .fill(c)
        .a11y_hidden()
}

/// Frames per second of the pulses: a slow fade reads the same stepped, and
/// a pulse then costs about a fifth of drawing at the display's rate.
const PULSE_FPS: f32 = 12.0;

/// A slow fade between `low` and full opacity, as (loop fraction, opacity)
/// stops: `low` at the start and end of each period, full halfway, eased in
/// and out (CSS `ease-in-out` at the quarter points).
const fn fade(low: f32) -> [(f32, f32); 9] {
    const fn at(low: f32, eased: f32) -> f32 {
        low + (1.0 - low) * eased
    }
    [
        (0.0, low),
        (0.125, at(low, 0.129)),
        (0.25, at(low, 0.5)),
        (0.375, at(low, 0.871)),
        (0.5, 1.0),
        (0.625, at(low, 0.871)),
        (0.75, at(low, 0.5)),
        (0.875, at(low, 0.129)),
        (1.0, low),
    ]
}

/// A pulsing opacity: its period (seconds) and fade.
pub(crate) struct Pulse {
    period: f32,
    stops: &'static [(f32, f32)],
}

/// Running markers and dots in the bars.
pub(crate) const MARKER: Pulse = Pulse {
    period: 1.6,
    stops: &fade(0.25),
};
/// The waiting dots (a reply about to start, a transcription).
pub(crate) const WAITING: Pulse = Pulse {
    period: 1.2,
    stops: &fade(0.2),
};
/// "Thinking…" while a thinking block streams.
pub(crate) const THINKING: Pulse = Pulse {
    period: 1.6,
    stops: &fade(0.45),
};
/// The label of an activity whose tool is running.
pub(crate) const ACTIVITY: Pulse = Pulse {
    period: 1.6,
    stops: &fade(0.5),
};
/// "running…" under an open activity's running step.
pub(crate) const STEP: Pulse = Pulse {
    period: 1.4,
    stops: &fade(0.4),
};
/// A running branch's card in the right bar.
pub(crate) const CARD: Pulse = Pulse {
    period: 1.6,
    stops: &fade(0.3),
};
/// The recording dot while dictating.
pub(crate) const RECORDING: Pulse = Pulse {
    period: 1.6,
    stops: &fade(0.35),
};
/// The mic button while dictating.
pub(crate) const MIC: Pulse = Pulse {
    period: 1.6,
    stops: &fade(0.82),
};

impl Pulse {
    pub(crate) fn spec(&self) -> rune::LoopSpec {
        self.delayed(0.0)
    }

    /// Lagging `delay` seconds behind pulses of the same period (they all
    /// follow the wall clock, so they stay in step). Reduced motion holds
    /// the faded pose, as Rune's eased opacity loops did.
    pub(crate) fn delayed(&self, delay: f32) -> rune::LoopSpec {
        rune::LoopSpec::cycle(rune::Cycle {
            period: self.period,
            phase: delay / self.period,
            stops: self.stops,
            still: self.stops[0].1,
            fps: PULSE_FPS,
        })
    }
}

/// A state marker: pulsing dot (running), ring (needs input), red dot
/// (error) or the identity colour.
pub(crate) fn marker(t: &burrow_protocol::Thread, dark: bool, size: f32) -> El {
    let c = thread_color(t, dark);
    match t.state {
        ThreadState::Running => dot(c, size).looping(MARKER.spec()),
        ThreadState::NeedsInput => el()
            .size(size, size)
            .radius(size / 2.0)
            .border(1.5, theme::theme(dark).text),
        _ => dot(c, size),
    }
}

/// A secondary (outlined) button.
pub(crate) fn button(label: impl Into<String>, key: impl Into<String>, dark: bool) -> El {
    theme::secondary(&label.into(), None, key, &theme::theme(dark))
}

/// A quiet button: text only until hovered.
pub(crate) fn link(label: impl Into<String>, key: impl Into<String>, dark: bool) -> El {
    theme::ghost(&label.into(), None, key, &theme::theme(dark))
}

/// One option of a segmented choice; the chosen one carries the accent.
pub(crate) fn choice(label: &str, key: String, on: bool, dark: bool) -> El {
    let t = theme::theme(dark);
    let e = text(label.to_string())
        .font(ty::UI)
        .padding(6.0)
        .px(11.0)
        .radius(8.0)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string())
        .key(key);
    if on {
        e.fill(t.accent_soft()).border(1.0, t.accent).color(t.text)
    } else {
        e.color(t.text_secondary)
            .border(1.0, t.card_border)
            .hover_fill(t.hover)
    }
}

/// A captioned row of choices (a model family, "Effort"). The choices wrap
/// among themselves, staying clear of the caption column. An empty caption
/// keeps the column, lining the row up with captioned ones; `None` has no
/// caption column at all.
fn choice_row(caption: Option<&str>, choices: Vec<El>, dark: bool) -> El {
    let choices = row()
        .gap(6.0)
        .flex_wrap()
        .grow(1.0)
        .min_w(0.0)
        .children(choices);
    let Some(caption) = caption else {
        return row().w_full().child(choices);
    };
    row()
        .w_full()
        .gap(6.0)
        .child(
            text(caption.to_string())
                .font(ty::SMALL)
                .color(theme::theme(dark).text3)
                .w(64.0)
                .padding(6.0)
                .px(0.0),
        )
        .child(choices)
}

/// The models on offer for `backend`: Claude Code's default, then one row
/// per family with "Latest" (the family's alias, which follows new
/// releases) and its exact versions (newest first); for Copilot, Codex or
/// Antigravity, the agent's default and its models (by maker, for
/// Copilot); for an agent that lists its models itself (OpenCode, with
/// hundreds), [`listed_model_rows`]. The composer's picker and Settings
/// show the same list; `pick` makes the handler for a model id or alias
/// (None: the default). Keys are `{prefix}{id}`, `{prefix}{alias}` and
/// `{prefix}default`. With `align`, the uncaptioned row (the default) lines
/// up with the captioned ones (the picker, under "Effort"); without, it
/// starts at the edge (Settings).
pub(crate) fn model_rows<H: Fn(&mut State) + 'static>(
    s: &State,
    current: Option<&str>,
    prefix: &str,
    dark: bool,
    backend: &str,
    align: bool,
    pick: impl Fn(Option<String>) -> H,
) -> Vec<El> {
    let current = current.unwrap_or("");
    let caption = |c: &'static str| (align || !c.is_empty()).then_some(c);
    if backends::lists_models(backend) {
        return listed_model_rows(s, current, prefix, dark, backend, pick);
    }
    if !view::is_claude(backend) {
        let mut default = Some(
            choice(
                &format!("{}'s default", backends::short_label(backend)),
                format!("{prefix}default"),
                current.is_empty(),
                dark,
            )
            .on_press(pick(None)),
        );
        let mut rows = Vec::new();
        for (caption_text, items) in view::model_groups(backend) {
            let mut choices: Vec<El> = items
                .into_iter()
                .map(|(id, short, full)| {
                    choice(&short, format!("{prefix}{id}"), current == id, dark)
                        .label(full)
                        .on_press(pick(Some(id.to_string())))
                })
                .collect();
            if caption_text.is_empty()
                && let Some(d) = default.take()
            {
                choices.insert(0, d);
            }
            rows.push(choice_row(caption(caption_text), choices, dark));
        }
        // No uncaptioned row (Codex's): the default gets one of its own.
        if let Some(d) = default {
            rows.insert(0, choice_row(caption(""), vec![d], dark));
        }
        return rows;
    }
    let default = choice(
        "Claude Code's default",
        format!("{prefix}default"),
        current.is_empty(),
        dark,
    )
    .on_press(pick(None));
    let mut rows = vec![choice_row(caption(""), vec![default], dark)];
    for (family, alias) in view::MODEL_FAMILIES {
        let latest = choice(
            "Latest",
            format!("{prefix}{alias}"),
            current.eq_ignore_ascii_case(alias),
            dark,
        )
        .label(format!("{family} (latest)"))
        .on_press(pick(Some(alias.to_string())));
        let versions = view::MODELS
            .iter()
            .filter(|m| m.family == *family)
            .map(|m| {
                choice(
                    m.version,
                    format!("{prefix}{}", m.id),
                    current == m.id,
                    dark,
                )
                .label(format!("{} {}", m.family, m.version))
                .on_press(pick(Some(m.id.to_string())))
            });
        let choices = std::iter::once(latest).chain(versions).collect();
        rows.push(choice_row(Some(family), choices, dark));
    }
    rows
}

/// How many models a search shows at most.
const SEARCH_CAP: usize = 60;

/// The picker for an agent that lists its models (OpenCode: often
/// hundreds, across its providers). Its default and the current model;
/// a search box; then, with no search, one row per provider with its
/// count, which opens to its models (one provider at a time), or the
/// models matching the search, grouped by provider, at most
/// [`SEARCH_CAP`]. The search and the open provider are the window's
/// (`State::model_filter`, `State::model_provider`), shared by the
/// composer's picker and Settings.
fn listed_model_rows<H: Fn(&mut State) + 'static>(
    s: &State,
    current: &str,
    prefix: &str,
    dark: bool,
    backend: &str,
    pick: impl Fn(Option<String>) -> H,
) -> Vec<El> {
    let t = theme::theme(dark);
    let models = view::listed_models(&s.model, backend);
    let chip = |m: &burrow_protocol::AgentModel| {
        choice(&m.name, format!("{prefix}{}", m.id), current == m.id, dark)
            .label(m.full_name())
            .on_press(pick(Some(m.id.clone())))
    };
    let mut top = vec![
        choice(
            &format!("{}'s default", backends::short_label(backend)),
            format!("{prefix}default"),
            current.is_empty(),
            dark,
        )
        .on_press(pick(None)),
    ];
    // The current model stays in reach while its provider is closed.
    if let Some(m) = models.iter().find(|m| m.id == current) {
        top.push(chip(m));
    } else if !current.is_empty() {
        top.push(
            choice(current, format!("{prefix}{current}"), true, dark)
                .on_press(pick(Some(current.to_string()))),
        );
    }
    let mut rows = vec![choice_row(None, top, dark)];
    let note = |msg: String| text(msg).font(ty::SMALL).color(t.text3).wrap();
    if models.is_empty() {
        rows.push(note(format!(
            "{}'s models show here once the daemon has asked it for them, a few seconds after it starts.",
            backends::label(backend)
        )));
        return rows;
    }
    let search_key = format!("{prefix}search");
    rows.push(
        row()
            .w_full()
            .gap(7.0)
            .padding(6.0)
            .px(10.0)
            .radius(8.0)
            .center_y()
            .fill(t.bg)
            .child(icon(&icons::SEARCH, 14.0).color(t.text3))
            .child(
                text_input(&s.model_filter, ty::UI)
                    .key(search_key)
                    .label("Search models")
                    .placeholder(format!("Search {} models", models.len()), t.text3)
                    .grow(1.0)
                    .min_w(0.0)
                    .on_edit(|s: &mut State| &mut s.model_filter)
                    .on_escape(|s: &mut State, _tx: &mut Tx| s.model_filter.clear()),
            ),
    );
    let caption = |p: &str, extra: String| {
        text(if p.is_empty() {
            extra.clone()
        } else {
            format!("{p}{extra}")
        })
        .font(ty::SMALL)
        .color(t.text3)
    };
    let query = s.model_filter.text.trim();
    if !query.is_empty() {
        let (groups, more) = view::search_models(models, query, SEARCH_CAP);
        if groups.is_empty() {
            rows.push(note(format!("No model matches \u{201c}{query}\u{201d}.")));
        }
        for (provider, found) in groups {
            rows.push(caption(provider, String::new()));
            rows.push(choice_row(
                None,
                found.into_iter().map(&chip).collect(),
                dark,
            ));
        }
        if more > 0 {
            rows.push(note(format!("{more} more \u{2014} refine your search.")));
        }
        return rows;
    }
    for (provider, n) in view::providers(models) {
        let open = s.model_provider.as_deref() == Some(provider);
        let name = if provider.is_empty() {
            "Other"
        } else {
            provider
        }
        .to_string();
        let toggle = name.clone();
        let key_part: String = provider
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let header = row()
            .w_full()
            .gap(6.0)
            .padding(6.0)
            .px(8.0)
            .radius(8.0)
            .center_y()
            .cursor(Cursor::Pointer)
            .role("button")
            .label(format!("{name}, {n} models"))
            .key(format!("{prefix}provider-{key_part}"))
            .hover_fill(t.hover)
            .child(
                icon(
                    if open {
                        &icons::CHEVRON_DOWN
                    } else {
                        &icons::CHEVRON_RIGHT
                    },
                    12.0,
                )
                .color(t.text3),
            )
            .child(text(name).font(ty::UI).color(t.text).grow(1.0).min_w(0.0))
            .child(text(format!("{n}")).font(ty::SMALL).color(t.text3))
            .on_press(move |s: &mut State| {
                let key = if toggle == "Other" {
                    String::new()
                } else {
                    toggle.clone()
                };
                s.model_provider = if s.model_provider.as_deref() == Some(key.as_str()) {
                    None
                } else {
                    Some(key)
                };
            });
        rows.push(header);
        if open {
            let chips = models
                .iter()
                .filter(|m| m.provider == provider)
                .map(&chip)
                .collect();
            rows.push(choice_row(None, chips, dark));
        }
    }
    rows
}

/// The permission modes `backend` offers, captioned "Permissions"; for
/// Copilot also its agent modes, captioned "Agent". `current` is a thread's
/// `permission_mode` (`None`: the agent's default); `pick` makes the
/// handler for a whole new value (`inherit` for the default; for Copilot,
/// a `backends::copilot_mode` value keeping the other half). Keys are
/// `{prefix}{value}`, and `{prefix}agent-{mode}` for Copilot's agent modes.
pub(crate) fn permission_rows<H: Fn(&mut State) + 'static>(
    current: Option<&str>,
    prefix: &str,
    dark: bool,
    backend: &str,
    pick: impl Fn(String) -> H,
) -> Vec<El> {
    let current = current.filter(|c| !c.is_empty()).unwrap_or("inherit");
    let mut rows = Vec::new();
    let (agent_mode, perms) = if backend == backends::COPILOT {
        backends::split_copilot_mode(current)
    } else {
        ("agent", current)
    };
    if backend == backends::COPILOT {
        let choices = backends::COPILOT_AGENT_MODES
            .iter()
            .map(|(m, label)| {
                choice(label, format!("{prefix}agent-{m}"), agent_mode == *m, dark)
                    .on_press(pick(backends::copilot_mode(m, perms)))
            })
            .collect();
        rows.push(choice_row(Some("Agent"), choices, dark));
    }
    let choices = backends::permission_modes(backend)
        .iter()
        .map(|(p, label)| {
            let value = if backend == backends::COPILOT {
                backends::copilot_mode(agent_mode, p)
            } else {
                p.to_string()
            };
            choice(label, format!("{prefix}{p}"), perms == *p, dark).on_press(pick(value))
        })
        .collect();
    rows.push(choice_row(Some("Permissions"), choices, dark));
    rows
}

/// "Default" and the effort `levels` (value, label: see
/// [`view::thread_efforts`]), after `caption` (`None`: none); keyed like
/// [`model_rows`].
pub(crate) fn effort_row<H: Fn(&mut State) + 'static>(
    caption: Option<&str>,
    current: Option<&str>,
    prefix: &str,
    dark: bool,
    levels: &[(String, String)],
    pick: impl Fn(Option<String>) -> H,
) -> El {
    let current = current.unwrap_or("");
    let mut choices = vec![
        choice(
            "Default",
            format!("{prefix}default"),
            current.is_empty(),
            dark,
        )
        .on_press(pick(None)),
    ];
    for (value, name) in levels {
        choices.push(
            choice(name, format!("{prefix}{value}"), current == value, dark)
                .on_press(pick(Some(value.clone()))),
        );
    }
    choice_row(caption, choices, dark)
}

/// Files dragged from another app anywhere over the conversation or the
/// composer become attachments, with the composer lit while they hover.
/// Native only: the web build gets no paths (phones will upload instead).
#[cfg(not(target_arch = "wasm32"))]
fn takes_dropped_files(e: El) -> El {
    e.on_drop_files(
        |s: &mut State, files: &[std::path::PathBuf], _tx: &mut Tx| {
            s.attach_files(files.iter().cloned())
        },
    )
    .on_drop_hover(|s: &mut State, over: bool, _tx: &mut Tx| s.drop_hover = over)
}

#[cfg(target_arch = "wasm32")]
fn takes_dropped_files(e: El) -> El {
    e
}

pub fn root(s: &State, cx: &mut Cx<State>) -> El {
    let dark = s.model.dark_with(cx.system_dark());
    let t = theme::theme(dark);
    let narrow = cx.layout_with("root", |r| r[2] < NARROW_W).unwrap_or(false);
    s.narrow.set(narrow);
    let mut main = row().w_full().h_full().fill(t.app);
    // Without hover (touch), row actions show at rest.
    let touch = narrow || cx.hover_none();
    if !narrow && s.left_open {
        main = main.child(left::bar(s, dark, touch).w(LEFT_W));
    }
    main = main.child(center(s, cx, dark, narrow));
    // The right bar only when the thread has branches to list.
    let has_branches = s.focused().is_some_and(|f| {
        s.model
            .children(f)
            .any(|c| c.anchor.is_some() && !c.archived)
    });
    // Not while a new session is composed or opening: the focus is still
    // the previous thread until the daemon answers.
    let new_session = s.new_root.is_some()
        || s.opening
            .as_ref()
            .is_some_and(|o| matches!(o.retry, crate::Retry::NewRoot { .. }));
    // A subagent's trace has no branches of its own: the parent's cards
    // would sit beside text they don't belong to.
    let trace = s
        .trace
        .as_ref()
        .is_some_and(|(th, _)| s.focused() == Some(th.as_str()));
    if !narrow && has_branches && !new_session && !trace {
        main = main.child(right::bar(s, cx, dark));
    }
    let mut root = el().key("root").w_full().h_full().child(main);
    // Dictation's keys, even while typing in the composer (the window's
    // `on_key` takes them when nothing has focus).
    #[cfg(not(target_arch = "wasm32"))]
    {
        root = root.on_key_preview(|s: &mut State, ev: &rune::KeyEvent, tx: &mut Tx| {
            crate::dictation::on_key(s, ev, tx)
                || crate::editor::on_key(s, ev, tx)
                || crate::overview_key(s, ev, tx)
                || comments::on_key(s, ev, tx)
        });
    }
    #[cfg(target_arch = "wasm32")]
    {
        root = root.on_key_preview(comments::on_key);
    }
    if narrow && s.drawer {
        root = root.child(drawer(s, dark, touch));
    }
    if let Some(tb) = overlays::branch_toolbar(s, cx, dark) {
        root = root.child(tb);
    }
    if let Some(p) = comments::popover(s, cx, dark) {
        root = root.child(p);
    }
    if let Some(o) = s.overlay {
        root = root.child(overlays::modal(s, o, dark));
    }
    if let Some(v) = conv::image_viewer(s) {
        root = root.child(v);
    }
    let mut layer = Vec::new();
    menu::build(s, cx, dark, &mut layer);
    root.children(layer)
}

fn drawer(s: &State, dark: bool, touch: bool) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .key("drawer")
        .child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(Color {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.45,
                })
                .on_press(|s: &mut State| s.drawer = false),
        )
        .child(
            left::bar(s, dark, touch)
                .absolute(0.0, 0.0)
                .w(LEFT_W.min(300.0))
                .h_full(),
        )
}

// ---------------------------------------------------------------- centre

fn center(s: &State, cx: &mut Cx<State>, dark: bool, narrow: bool) -> El {
    let t = theme::theme(dark);
    let mut c = col()
        .key("center")
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg);
    if let Some(e) = &s.error {
        c = c.child(error_banner(e, dark));
    }
    if let Some(cwd) = &s.new_root {
        return takes_dropped_files(c)
            .child(
                header_bar(dark)
                    .child(menu_button(narrow, s.left_open, dark))
                    .child(
                        text(s.new_session_title(s.new_topic.as_deref()))
                            .font(ty::TITLE)
                            .color(t.text)
                            .truncate(),
                    )
                    .child(
                        theme::ghost(&view::folder_name(cwd), Some(&icons::FOLDER), "new-folder", &t)
                            .help(format!("Runs in {cwd}. Click to pick another folder."))
                            .on_press(|s: &mut State| s.show_overlay(crate::Overlay::NewSession)),
                    ),
            )
            .children((!s.composer_max).then(|| {
                col()
                    .grow(1.0)
                    .min_h(0.0)
                    .w_full()
                    .center()
                    .gap(12.0)
                    .child(icon(&icons::LOGO, 56.0))
                    .child(
                        text(format!(
                            "What should {} work on?",
                            backends::short_label(&s.new_session_backend())
                        ))
                        .font(ty::TITLE)
                        .color(t.text),
                    )
                    .child(
                        text(format!(
                            "{} runs in this folder with your usual settings, instructions, skills and MCP servers.",
                            backends::label(&s.new_session_backend())
                        ))
                            .font(ty::UI)
                            .color(t.text_secondary)
                            .wrap()
                            .max_w(460.0),
                    )
                    .child(link("Cancel", "new-root-cancel", dark).on_press(|s: &mut State| s.cancel_new_root()))
            }))
            .child(composer::composer(s, cx, None, dark, narrow));
    }
    if let Some(o) = &s.opening {
        return c
            .child(
                header_bar(dark)
                    .child(menu_button(narrow, s.left_open, dark))
                    .child(
                        text(o.title.clone())
                            .font(ty::TITLE)
                            .color(t.text)
                            .truncate(),
                    ),
            )
            .child(conv::opening(s, o, dark));
    }
    if s.overview_shows() {
        return overview::page(s, cx, c, dark, narrow);
    }
    let Some(focus) = s.focused().map(str::to_string) else {
        let note = match &s.remote {
            Some(r) if !s.model.connected => r.note.clone(),
            _ if s.status.is_empty() => "Start a session, or pick one on the left.".to_string(),
            _ => s.status.clone(),
        };
        let failed = s
            .remote
            .as_ref()
            .is_some_and(|r| r.failed && !s.model.connected);
        return c
            .child(header_bar(dark).child(menu_button(narrow, s.left_open, dark)))
            .child(
                col()
                    .grow(1.0)
                    .w_full()
                    .center()
                    .gap(14.0)
                    .child(icon(&icons::LOGO, 64.0))
                    .child(text("Burrow").font(ty::TITLE).color(t.text))
                    .child(
                        text(note)
                            .key("empty-note")
                            .font(ty::UI)
                            .color(if failed { t.danger } else { t.text_secondary })
                            .wrap()
                            .max_w(560.0),
                    )
                    .children(remote_agents(s, dark))
                    .child(
                        row()
                            .gap(8.0)
                            .child(
                                theme::primary("New session", Some(&icons::PLUS), "empty-new", &t)
                                    .on_press_tx(|s: &mut State, tx: &mut Tx| {
                                        s.begin_new_session(None, tx)
                                    }),
                            )
                            .child(
                                theme::secondary(
                                    "Import a session",
                                    Some(&icons::IMPORT),
                                    "empty-import",
                                    &t,
                                )
                                .on_press(|s: &mut State| s.show_overlay(crate::Overlay::Import)),
                            ),
                    ),
            );
    };
    c = c.child(header(s, &focus, dark, narrow));
    let mut panes = row().grow(1.0).min_h(0.0).w_full().fill(t.bg);
    if !narrow
        && let Some(p) = s.split_parent.as_deref()
        && s.model.thread(p).is_some()
    {
        panes = panes
            .child(conv::pane(s, cx, p, conv::PaneRole::SplitParent, dark))
            .child(el().w(1.0).h_full().fill(t.separator));
    }
    panes = panes.child(match &s.trace {
        Some((th, task)) if *th == focus => trace::pane(s, cx, th, task, dark),
        _ => conv::pane(s, cx, &focus, conv::PaneRole::Focused, dark),
    });
    // Collapsed rather than dropped, so the conversation keeps its scroll.
    if s.composer_max {
        panes = panes.grow(0.0).h(0.0);
    }
    let composer = composer::composer(s, cx, Some(&focus), dark, narrow);
    takes_dropped_files(c).child(panes).child(composer)
}

/// On a remote host's window: which agent CLIs it has, signed in or not,
/// and a daemon of another version (the host's own install).
fn remote_agents(s: &State, dark: bool) -> Option<El> {
    let t = theme::theme(dark);
    let r = s.remote.as_ref()?;
    let report = r.report.as_ref()?;
    let mut c = col().key("remote-agents").gap(4.0).center().child(
        text(format!("On {}:", r.host))
            .font(ty::SMALL)
            .color(t.text_secondary),
    );
    for (i, (line, ok)) in crate::hosts::backend_lines(report).into_iter().enumerate() {
        c = c.child(
            text(format!(
                "{} {line}",
                if ok { "\u{2713}" } else { "\u{2715}" }
            ))
            .key(format!("remote-agent-{i}"))
            .font(ty::SMALL)
            .color(if ok { t.text_secondary } else { t.text3 }),
        );
    }
    if s.model.connected && s.model.protocol != burrow_protocol::PROTOCOL_VERSION {
        let whose = report.foreign.as_deref().unwrap_or("its own burrowd");
        c = c.child(
            text(format!(
                "{} runs a different version of Burrow ({whose}); stop it there to let this \
                 window start its own.",
                r.host
            ))
            .font(ty::SMALL)
            .color(t.danger)
            .wrap()
            .max_w(560.0),
        );
    }
    Some(c)
}

fn header_bar(dark: bool) -> El {
    let t = theme::theme(dark);
    row()
        .key("header")
        .w_full()
        .h(52.0)
        .gap(6.0)
        .px(14.0)
        .center_y()
        .fill(t.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator)
}

fn menu_button(narrow: bool, left_open: bool, dark: bool) -> El {
    let t = theme::theme(dark);
    if narrow {
        theme::icon_button(&icons::MENU, "Menu", "menu", &t)
            .on_press(|s: &mut State| s.drawer = true)
    } else if !left_open {
        theme::icon_button(&icons::SIDEBAR, "Show sidebar", "menu", &t)
            .on_press(|s: &mut State| s.left_open = true)
    } else {
        el()
    }
}

/// Breadcrumb (root → focus, tinted crumbs) plus the thread's actions:
/// rename, re-roll colour, mark for parent, Up (SPEC §6.7, §6.8).
fn header(s: &State, focus: &str, dark: bool, narrow: bool) -> El {
    let t = theme::theme(dark);
    let mut r = header_bar(dark).child(menu_button(narrow, s.left_open, dark));
    let crumbs = view::breadcrumb(&s.model, focus);
    let n = crumbs.len();
    // On a phone only the last two crumbs fit.
    let skip = if narrow { n.saturating_sub(2) } else { 0 };
    let mut trail = row().gap(6.0).center_y().shrink().min_w(0.0);
    for (i, cr) in crumbs.into_iter().enumerate().skip(skip) {
        if i > skip {
            trail = trail.child(icon(&icons::CHEVRON_RIGHT, 14.0).color(t.text3));
        }
        let last = i + 1 == n;
        if last && s.renaming.as_deref() == Some(focus) {
            let id = focus.to_string();
            trail = trail.child(
                text_input(&s.rename_edit, ty::UI)
                    .key("rename-input")
                    .label("Thread title")
                    .w(260.0)
                    .padding(5.0)
                    .px(8.0)
                    .radius(7.0)
                    .fill(t.raised)
                    .border(1.0, t.accent)
                    .on_edit(|s: &mut State| &mut s.rename_edit)
                    .on_submit(move |s: &mut State, _tx: &mut Tx| {
                        let title = s.rename_edit.text.trim().to_string();
                        if !title.is_empty() {
                            s.send(ClientMsg::SetTitle {
                                thread: id.clone(),
                                title,
                            });
                        }
                        s.renaming = None;
                    })
                    .on_escape(|s: &mut State, _tx: &mut Tx| s.renaming = None),
            );
            continue;
        }
        let id = cr.thread_id.clone();
        let mut crumb = row()
            .gap(6.0)
            .padding(4.0)
            .px(6.0)
            .radius(7.0)
            .center_y()
            .shrink()
            .min_w(0.0)
            .hover_fill(t.hover)
            .cursor(Cursor::Pointer)
            .key(format!("crumb-{}", cr.thread_id))
            .on_press_tx(move |s: &mut State, tx: &mut Tx| s.open(&id, tx));
        if let Some(c) = swatch_rgb(cr.color.as_deref(), dark) {
            crumb = crumb.child(dot(c, 7.0));
        }
        crumb = crumb.child(
            text(cr.label)
                .font(if last { ty::TITLE } else { ty::UI })
                .color(if last { t.text } else { t.text_secondary })
                .truncate(),
        );
        trail = trail.child(crumb);
    }
    r = r.child(trail).child(el().grow(1.0));
    let th = s.model.thread(focus);
    if !narrow && s.renaming.is_none() {
        let id = focus.to_string();
        let title = th.and_then(|t| t.title.clone()).unwrap_or_default();
        r = r.child(
            theme::icon_button(&icons::PENCIL, "Rename", "rename", &t).on_press_tx(
                move |s: &mut State, tx: &mut Tx| {
                    s.renaming = Some(id.clone());
                    s.rename_edit = rune::TextEdit::new(title.clone());
                    tx.focus("rename-input", false);
                },
            ),
        );
    }
    if th.is_some_and(|t| t.color.is_some()) && !narrow {
        let id = focus.to_string();
        r = r.child(
            theme::icon_button(&icons::REFRESH, "New colour", "reroll", &t).on_press(
                move |s: &mut State| {
                    s.send(ClientMsg::RerollColor { thread: id.clone() });
                },
            ),
        );
    }
    // Jump to the same session in a terminal: `claude --resume`,
    // `copilot --resume` or `codex resume` (SPEC §5.5).
    if let Some(th) = th.filter(|t| !t.session_id.is_empty())
        && !narrow
    {
        let cmd = format!(
            "cd {} && {}",
            shell_quote(&th.cwd),
            backends::resume_command(&th.backend, &th.session_id)
        );
        r = r.child(
            theme::icon_button(
                &icons::TERMINAL,
                "Copy the command that resumes this session in a terminal",
                "copy-resume",
                &t,
            )
            .on_press_tx(move |_s: &mut State, tx: &mut Tx| tx.copy(cmd.clone())),
        );
    }
    // Pin it above the topics in the left bar, or unpin it.
    if let Some(th) = th.filter(|t| !t.archived) {
        let id = focus.to_string();
        let todo = th.todo;
        r = r.child(
            if todo {
                theme::secondary("Pinned", Some(&icons::PIN), "todo", &t)
                    .help("Pinned in the left bar. Click to unpin.")
            } else {
                theme::icon_button(&icons::PIN, "Pin in the left bar", "todo", &t)
            }
            .on_press(move |s: &mut State| s.set_todo(&id, !todo)),
        );
    }
    // Archive the thread (a root takes its branches along), or restore it.
    if let Some(th) = th {
        let id = focus.to_string();
        let archived = th.archived;
        r = r.child(
            if archived {
                theme::secondary("Restore", Some(&icons::UNARCHIVE), "unarchive", &t)
                    .help("This thread is archived. Restore it to the lists.")
            } else {
                theme::icon_button(
                    &icons::ARCHIVE,
                    if th.is_root() {
                        "Archive this session and its branches"
                    } else {
                        "Archive this branch"
                    },
                    "archive",
                    &t,
                )
            }
            .on_press(move |s: &mut State| s.set_archived(&id, !archived)),
        );
    }
    // The folder the agent works in, in the code editor or the file manager
    // (its icon says which). Named, as agents move between folders.
    if !narrow
        && cfg!(not(target_arch = "wasm32"))
        && let Some(w) = s.workspace(focus)
    {
        let id = focus.to_string();
        let app = s.folder_app(focus, &w.folder);
        let app_name = crate::editor::app_name(&app);
        let name = crate::editor::name_of(&w.folder).to_string();
        let button = row()
            .key("open-editor")
            .gap(6.0)
            .padding(6.0)
            .px(11.0)
            .center_y()
            .hover_fill(t.hover)
            .cursor(Cursor::Pointer)
            .role("button")
            .label(format!("Open {name} in {app_name}"))
            .help(format!(
                "Open {} in {app_name} ({})",
                w.folder,
                crate::editor::SHORTCUT.label()
            ))
            .child(icon(icons::app(&app), 15.0).color(t.text_secondary))
            .child(
                text(name)
                    .font(ty::UI)
                    .color(t.text)
                    .truncate()
                    .max_w(170.0),
            )
            .on_press(move |s: &mut State| s.open_folder(&id, None));
        r = r
            .child(el().w(4.0))
            .child(split_button(button, MenuKind::Editor, focus, &t));
    }
    // Mark for parent (docs/CONCLUSIONS.md): a toggle, lit while on.
    if let Some(b) = th.filter(|t| t.anchor.as_ref().is_some_and(|a| !a.handover)) {
        let child = focus.to_string();
        let mut button = if b.marked {
            theme::secondary("Marked", Some(&icons::MARK), "mark", &t)
                .fill(t.accent_soft())
                .help(
                    "The thread above hears about this branch and its conclusion. Click to unmark.",
                )
        } else {
            theme::secondary("Mark for parent", Some(&icons::MARK), "mark", &t)
                .help("Let the thread above hear about this branch, with its conclusion")
        };
        button = button.on_press(move |s: &mut State| s.toggle_marked(&child));
        r = r
            .child(el().w(4.0))
            .child(split_button(button, MenuKind::Mark, focus, &t));
    }
    // Up: a branch's parent, or from a session to the overview (in the
    // same place, so the hand finds it).
    if let Some(th) = th {
        let n = view::unread_descendants(&s.model, focus);
        let label = if n > 0 && th.parent_id.is_some() {
            format!("Up \u{00b7} {n}")
        } else {
            "Up".into()
        };
        let help = if th.parent_id.is_some() {
            "Back to the parent"
        } else {
            "Back to the overview"
        };
        r = r.child(split_button(
            theme::secondary(&label, Some(&icons::UP), "up", &t)
                .help(help)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.go_up(tx)),
            MenuKind::Up,
            focus,
            &t,
        ));
    }
    r
}

/// A button with an arrow on its right that opens the thread menu of
/// `kind` ("… and archive") under it; a click on the button itself does
/// the plain action.
fn split_button(button: El, kind: MenuKind, thread: &str, t: &theme::Theme) -> El {
    let id = thread.to_string();
    let arrow = el()
        .key(menu::arrow_key(kind))
        .padding(6.0)
        .px(5.0)
        .center()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label("More")
        .help(match kind {
            MenuKind::Up => "Up and archive",
            MenuKind::Editor => "Open with another app, other folders, changed files",
            _ => "Conclude, mark and archive",
        })
        .child(icon(&icons::CHEVRON_DOWN, 14.0).color(t.text_secondary))
        .on_press(move |s: &mut State| menu::open(s, &id, (0.0, 0.0), kind));
    row()
        .center_y()
        .radius(8.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .clip_rounded(8.0)
        .child(button.radius(0.0).border(0.0, t.card_border))
        .child(el().w(1.0).h(18.0).fill(t.card_border).a11y_hidden())
        .child(arrow)
}

/// `s` as one POSIX shell word.
fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+,:@%".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn error_banner(msg: &str, dark: bool) -> El {
    let t = theme::theme(dark);
    row()
        .key("error-banner")
        .w_full()
        .gap(10.0)
        .padding(10.0)
        .px(16.0)
        .center_y()
        .fill(t.danger.alpha(0.14))
        .border_sides([0.0, 0.0, 1.0, 0.0], t.danger.alpha(0.35))
        .child(icon(&icons::WARNING, 17.0).color(t.danger))
        .child(
            text(msg.to_string())
                .font(ty::UI)
                .color(t.text)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            theme::icon_button(&icons::CLOSE, "Dismiss", "error-dismiss", &t)
                .on_press(|s: &mut State| s.error = None),
        )
}
