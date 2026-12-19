//! Burrow's look: warm, layered greys (sidebars darker than the conversation,
//! cards and inputs lighter), soft text instead of pure white, one accent
//! (the orange of the app icon) for primary actions, and shared controls.

use rune::{Color, Cursor, El, Family, TextStyle, el, icon, row, text};
use rune_kit::markdown::MarkdownStyle;

use super::icons;

/// `0xRRGGBB` (sRGB) as a Rune colour (Rune works in linear light).
fn hex(c: u32) -> Color {
    super::rgb(c)
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub dark: bool,
    /// Conversation background.
    pub bg: Color,
    /// Sidebars and the header: a step darker than the conversation.
    pub app: Color,
    /// Cards, the composer, menus.
    pub card: Color,
    /// User messages, inputs, selected rows.
    pub raised: Color,
    pub hover: Color,
    pub card_border: Color,
    pub separator: Color,
    pub text: Color,
    pub text_secondary: Color,
    pub text3: Color,
    pub accent: Color,
    pub accent_hover: Color,
    pub on_accent: Color,
    pub danger: Color,
    pub shadow: Color,
}

impl Theme {
    pub fn accent_soft(&self) -> Color {
        self.accent.alpha(if self.dark { 0.16 } else { 0.12 })
    }
}

/// This window is a work window (docs/PROFILES.md): its sidebars and header
/// are blue. One window per process, so one flag.
static WORK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tints the window for work (`features::WORK_WINDOW`), or not.
pub fn set_work(on: bool) {
    WORK.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_work() -> bool {
    WORK.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn theme(dark: bool) -> Theme {
    let work = is_work();
    if dark {
        Theme {
            dark,
            bg: hex(0x262624),
            app: hex(if work { 0x16213a } else { 0x1d1c1a }),
            card: hex(0x302f2c),
            raised: hex(0x383733),
            hover: hex(0x3a3935),
            card_border: hex(0x45433e),
            separator: hex(0x33322e),
            text: hex(0xebe8e1),
            text_secondary: hex(0xaba79e),
            text3: hex(0x7e7a72),
            accent: hex(0xe3894c),
            accent_hover: hex(0xec9a60),
            on_accent: hex(0x1d1c1a),
            danger: hex(0xe5675c),
            shadow: Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.35,
            },
        }
    } else {
        Theme {
            dark,
            bg: hex(0xfaf9f6),
            app: hex(if work { 0xe3ebf7 } else { 0xf0eee9 }),
            card: hex(0xffffff),
            raised: hex(0xefece5),
            hover: hex(0xe8e4dc),
            card_border: hex(0xdcd7cd),
            separator: hex(0xe6e2da),
            text: hex(0x2a2825),
            text_secondary: hex(0x5f5b53),
            text3: hex(0x8d897f),
            accent: hex(0xc4621f),
            accent_hover: hex(0xae5517),
            on_accent: hex(0xffffff),
            danger: hex(0xc8473d),
            shadow: Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.12,
            },
        }
    }
}

/// Type scale for the interface (the conversation uses [`markdown`]).
pub mod ty {
    use rune::TextStyle;
    pub const UI: TextStyle = TextStyle::new(13.5, 420.0);
    pub const UI_STRONG: TextStyle = TextStyle::new(13.5, 560.0);
    pub const SMALL: TextStyle = TextStyle::new(12.0, 450.0);
    pub const SECTION: TextStyle = TextStyle::new(11.0, 620.0).tracking(0.6);
    pub const TITLE: TextStyle = TextStyle::new(14.5, 600.0);
    pub const INPUT: TextStyle = TextStyle::new(15.0, 420.0).lh(22.0);
    pub const MONO: TextStyle = TextStyle::new(12.0, 450.0).mono();
}

/// Serif for Claude's replies when chosen in Settings, falling back to sans.
pub const SERIF: Family = Family::Named("Georgia, Noto Serif, DejaVu Serif");

/// Interface fonts (setting `ui_font`), as Rune's sans family list: Google's
/// Noto Sans where installed, else the bundled Inter.
pub fn sans_families(setting: &str) -> &'static str {
    match setting {
        "inter" => "Inter",
        _ => "Noto Sans, Inter",
    }
}

/// Markdown look for a message: replies in serif (setting `reply_font`),
/// prompts in sans, both a size up from the interface.
pub fn markdown(t: &Theme, serif: bool) -> MarkdownStyle {
    let body = if serif {
        TextStyle::new(16.0, 400.0).lh(26.0).family(SERIF)
    } else {
        TextStyle::new(15.0, 400.0).lh(24.5)
    };
    MarkdownStyle::from_kit(&kit(t))
        .text(t.text)
        .muted(t.text_secondary)
        .link(t.accent)
        .strong_color(t.text)
        .heading_color(t.text)
        .body_font(body)
        .heading_font(1, TextStyle::new(20.0, 640.0).lh(28.0))
        .heading_font(2, TextStyle::new(17.0, 630.0).lh(26.0))
        .heading_font(3, TextStyle::new(15.5, 620.0).lh(24.0))
        .inline_code_bg(t.raised)
        .code_block(if t.dark { hex(0x1d1c1a) } else { t.raised }, t.separator)
        .code_block_radius(10.0)
        .code_block_font(TextStyle::new(13.0, 420.0).lh(20.0).mono())
        .quote_rule(t.card_border)
        .rule(t.separator)
        .selection(t.accent.alpha(0.32))
}

/// rune-kit's tokens in Burrow's colours (menus, Markdown).
pub fn kit(t: &Theme) -> rune_kit::Kit {
    rune_kit::Kit::from_palette(rune_kit::PaletteSeed {
        bg: t.bg,
        fg: t.text,
        accent: t.accent,
    })
}

/// Primary action: accent fill.
pub fn primary(
    label: &str,
    glyph: Option<&'static rune::Icon>,
    key: impl Into<String>,
    t: &Theme,
) -> El {
    let mut r = row()
        .key(key.into())
        .gap(6.0)
        .padding(7.0)
        .px(13.0)
        .radius(8.0)
        .center_y()
        .fill(t.accent)
        .hover_fill(t.accent_hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string());
    if let Some(g) = glyph {
        r = r.child(icon(g, 15.0).color(t.on_accent));
    }
    r.child(
        text(label.to_string())
            .font(ty::UI_STRONG)
            .color(t.on_accent),
    )
}

/// Secondary action: outlined, fills on hover.
pub fn secondary(
    label: &str,
    glyph: Option<&'static rune::Icon>,
    key: impl Into<String>,
    t: &Theme,
) -> El {
    let mut r = row()
        .key(key.into())
        .gap(6.0)
        .padding(6.0)
        .px(11.0)
        .radius(8.0)
        .center_y()
        .fill(t.card)
        .border(1.0, t.card_border)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string());
    if let Some(g) = glyph {
        r = r.child(icon(g, 15.0).color(t.text_secondary));
    }
    r.child(text(label.to_string()).font(ty::UI).color(t.text))
}

/// Quiet action: no frame until hovered.
pub fn ghost(
    label: &str,
    glyph: Option<&'static rune::Icon>,
    key: impl Into<String>,
    t: &Theme,
) -> El {
    let mut r = row()
        .key(key.into())
        .gap(6.0)
        .padding(5.0)
        .px(8.0)
        .radius(7.0)
        .center_y()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string());
    if let Some(g) = glyph {
        r = r.child(icon(g, 15.0).color(t.text_secondary));
    }
    if !label.is_empty() {
        r = r.child(text(label.to_string()).font(ty::UI).color(t.text_secondary));
    }
    r
}

/// Square icon button with an accessible label.
pub fn icon_button(
    glyph: &'static rune::Icon,
    label: &str,
    key: impl Into<String>,
    t: &Theme,
) -> El {
    el().key(key.into())
        .size(30.0, 30.0)
        .radius(8.0)
        .center()
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string())
        .child(icon(glyph, 17.0).color(t.text_secondary))
}

/// The round send button of the composer.
pub fn send_button(enabled: bool, t: &Theme) -> El {
    let fill = if enabled { t.accent } else { t.raised };
    let ink = if enabled { t.on_accent } else { t.text3 };
    let mut b = el()
        .key("send")
        .size(34.0, 34.0)
        .radius(10.0)
        .center()
        .fill(fill)
        .role("button")
        .label("Send")
        .child(icon(&icons::SEND, 18.0).color(ink));
    if enabled {
        b = b.hover_fill(t.accent_hover).cursor(Cursor::Pointer);
    }
    b
}

/// Small rounded label, e.g. the model pill or an attachment.
pub fn pill(
    label: &str,
    glyph: Option<&'static rune::Icon>,
    key: impl Into<String>,
    t: &Theme,
) -> El {
    let mut r = row()
        .key(key.into())
        .gap(5.0)
        .padding(4.0)
        .px(9.0)
        .radius(999.0)
        .center_y()
        .fill(t.raised)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label.to_string());
    if let Some(g) = glyph {
        r = r.child(icon(g, 13.0).color(t.text_secondary));
    }
    // Truncates when the pill is let shrink (a narrow composer).
    r.child(
        text(label.to_string())
            .font(ty::SMALL)
            .color(t.text_secondary)
            .truncate(),
    )
}

/// An on/off pill beside [`pill`]s (Ultracode): quiet when off, accent when
/// on. `show_label: false` leaves only the icon (narrow layouts); `label`
/// still names it for assistive technology.
pub fn toggle_pill(
    label: &str,
    show_label: bool,
    glyph: &'static rune::Icon,
    on: bool,
    key: impl Into<String>,
    t: &Theme,
) -> El {
    let ink = if on { t.accent } else { t.text_secondary };
    let mut r = row()
        .key(key.into())
        .gap(5.0)
        .padding(4.0)
        .px(if show_label { 9.0 } else { 7.0 })
        .radius(999.0)
        .center_y()
        .cursor(Cursor::Pointer)
        .role("switch")
        .checked(on)
        .label(label.to_string())
        .child(icon(glyph, 13.0).color(ink));
    r = if on {
        r.fill(t.accent_soft())
            .border(1.0, t.accent)
            .hover_fill(t.accent.alpha(0.26))
    } else {
        r.fill(t.raised).hover_fill(t.hover)
    };
    if show_label {
        r = r.child(text(label.to_string()).font(ty::SMALL).color(if on {
            t.text
        } else {
            t.text_secondary
        }));
    }
    r
}
