//! The context meter in the composer's footer, beside the model picker: a
//! small ring that fills as the thread's context window fills (amber from
//! 70 %, red from 90 %), with "84k of 200k tokens" on hover.

use burrow_client::context::{self, Level};
use burrow_protocol::Thread;
use rune::{Color, El, LineCap, Shape, canvas_with, el};

use super::theme as th;

/// Diameter of the ring, in points.
const RING: f32 = 15.0;
const STROKE: f32 = 2.5;
/// Segments of a whole circle.
const SEGMENTS: usize = 48;

/// Amber, for a window 70 % full (the theme has no warning colour).
fn amber(dark: bool) -> Color {
    super::rgb(if dark { 0xe0a43a } else { 0xb7791f })
}

/// `thread`'s context meter; None while its use is unknown.
pub fn meter(thread: &Thread, t: &th::Theme) -> Option<El> {
    let m = context::meter(&thread.context?);
    let fill = match m.level {
        Level::Normal => t.text_secondary,
        Level::Warn => amber(t.dark),
        Level::Full => t.danger,
    };
    let track = t.card_border;
    let share = m.fraction.unwrap_or(0.0) as f32;
    let ring = canvas_with(move |[w, h], _scale| ring(w, h, share, track, fill)).size(RING, RING);
    Some(
        el().key("context-meter")
            .size(24.0, 24.0)
            .center()
            .radius(999.0)
            .role("img")
            .label(format!("Context: {}", m.label))
            .help(m.label)
            .child(ring),
    )
}

/// A ring inside `w` × `h`: the whole circle in `track`, and from twelve
/// o'clock clockwise `share` of it in `fill`.
fn ring(w: f32, h: f32, share: f32, track: Color, fill: Color) -> Shape {
    let r = (w.min(h) - STROKE) / 2.0;
    let (cx, cy) = (w / 2.0, h / 2.0);
    let at = |turn: f32| {
        let a = (turn - 0.25) * std::f32::consts::TAU;
        [cx + r * a.cos(), cy + r * a.sin()]
    };
    let whole: Vec<[f32; 2]> = (0..SEGMENTS)
        .map(|i| at(i as f32 / SEGMENTS as f32))
        .collect();
    let mut shape = Shape::new().stroke_with(whole, true, STROKE, LineCap::Butt, track);
    let share = share.clamp(0.0, 1.0);
    if share > 0.0 {
        let steps = ((share * SEGMENTS as f32).ceil() as usize).max(1);
        let arc: Vec<[f32; 2]> = (0..=steps)
            .map(|i| at(share * i as f32 / steps as f32))
            .collect();
        shape = shape.stroke_with(arc, share >= 1.0, STROKE, LineCap::Round, fill);
    }
    shape
}
