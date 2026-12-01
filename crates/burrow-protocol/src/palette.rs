//! Thread identity colours (SPEC §6.4).
//!
//! Based on Kelly's 22 colours of maximum contrast, minus black and white,
//! and minus Kelly's grey (grey is reserved for "running"). Each hue has a
//! variant tuned for the dark theme (lifted so it reads as a highlight tint and
//! underline on ~#16181d) and one for the light theme (deepened for contrast on
//! white). Distinct hues, never shades of one hue.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Swatch {
    /// Stable key stored in the DB and sent on the wire.
    pub key: &'static str,
    pub name: &'static str,
    /// Kelly's original sRGB value.
    pub kelly: u32,
    /// 0xRRGGBB for the dark theme.
    pub dark: u32,
    /// 0xRRGGBB for the light theme.
    pub light: u32,
}

pub const PALETTE: &[Swatch] = &[
    Swatch {
        key: "yellow",
        name: "Vivid yellow",
        kelly: 0xF3C300,
        dark: 0xF3C300,
        light: 0xB58F00,
    },
    Swatch {
        key: "purple",
        name: "Strong purple",
        kelly: 0x875692,
        dark: 0xB07CC0,
        light: 0x7A4886,
    },
    Swatch {
        key: "orange",
        name: "Vivid orange",
        kelly: 0xF38400,
        dark: 0xF38400,
        light: 0xC86A00,
    },
    Swatch {
        key: "light_blue",
        name: "Very light blue",
        kelly: 0xA1CAF1,
        dark: 0xA1CAF1,
        light: 0x4F8FC9,
    },
    Swatch {
        key: "red",
        name: "Vivid red",
        kelly: 0xBE0032,
        dark: 0xE8405F,
        light: 0xBE0032,
    },
    Swatch {
        key: "buff",
        name: "Grayish yellow",
        kelly: 0xC2B280,
        dark: 0xD2C495,
        light: 0x8F7F4C,
    },
    Swatch {
        key: "green",
        name: "Vivid green",
        kelly: 0x008856,
        dark: 0x2DB37A,
        light: 0x007A4D,
    },
    Swatch {
        key: "purplish_pink",
        name: "Strong purplish pink",
        kelly: 0xE68FAC,
        dark: 0xE68FAC,
        light: 0xC2557A,
    },
    Swatch {
        key: "blue",
        name: "Strong blue",
        kelly: 0x0067A5,
        dark: 0x3A95D6,
        light: 0x0067A5,
    },
    Swatch {
        key: "yellowish_pink",
        name: "Strong yellowish pink",
        kelly: 0xF99379,
        dark: 0xF99379,
        light: 0xD2603F,
    },
    Swatch {
        key: "violet",
        name: "Strong violet",
        kelly: 0x604E97,
        dark: 0x8E7DD0,
        light: 0x604E97,
    },
    Swatch {
        key: "orange_yellow",
        name: "Vivid orange yellow",
        kelly: 0xF6A600,
        dark: 0xF6A600,
        light: 0xB87C00,
    },
    Swatch {
        key: "purplish_red",
        name: "Strong purplish red",
        kelly: 0xB3446C,
        dark: 0xD8678F,
        light: 0xB3446C,
    },
    Swatch {
        key: "greenish_yellow",
        name: "Vivid greenish yellow",
        kelly: 0xDCD300,
        dark: 0xDCD300,
        light: 0x8F8900,
    },
    Swatch {
        key: "reddish_brown",
        name: "Strong reddish brown",
        kelly: 0x882D17,
        dark: 0xC0603F,
        light: 0x882D17,
    },
    Swatch {
        key: "yellow_green",
        name: "Vivid yellowish green",
        kelly: 0x8DB600,
        dark: 0x9BC81A,
        light: 0x5F7D00,
    },
    Swatch {
        key: "yellowish_brown",
        name: "Deep yellowish brown",
        kelly: 0x654522,
        dark: 0xB08A5A,
        light: 0x654522,
    },
    Swatch {
        key: "reddish_orange",
        name: "Vivid reddish orange",
        kelly: 0xE25822,
        dark: 0xEC6B37,
        light: 0xC2451A,
    },
    Swatch {
        key: "olive_green",
        name: "Dark olive green",
        kelly: 0x2B3D26,
        dark: 0x7E9B6A,
        light: 0x3E5636,
    },
];

/// Muted grey used for running / needs-input / error highlights (§6.3).
pub const PENDING_DARK: u32 = 0x8A8F98;
pub const PENDING_LIGHT: u32 = 0x9AA0A8;
/// Border colour for the error state (§6.3).
pub const ERROR_DARK: u32 = 0xE5534B;
pub const ERROR_LIGHT: u32 = 0xC93C37;

pub fn swatch(key: &str) -> Option<&'static Swatch> {
    PALETTE.iter().find(|s| s.key == key)
}

/// `#rrggbb` for a palette key in the given theme.
pub fn hex(key: &str, dark: bool) -> Option<String> {
    swatch(key).map(|s| format!("#{:06x}", if dark { s.dark } else { s.light }))
}

/// Pick a colour for a thread that just finished for the first time (§6.4).
///
/// * `avoid`: colours of the parent and siblings — never picked while any
///   other colour is available.
/// * `tree_colors`: every colour already used in the tree (with repeats);
///   among allowed colours the least-used ones win.
/// * `rand_index(n)` returns a uniform index in `0..n`.
pub fn assign_color(
    avoid: &[&str],
    tree_colors: &[&str],
    mut rand_index: impl FnMut(usize) -> usize,
) -> &'static str {
    let mut candidates: Vec<&Swatch> = PALETTE.iter().filter(|s| !avoid.contains(&s.key)).collect();
    if candidates.is_empty() {
        // Palette exhausted among parent + siblings: reuse is fine.
        candidates = PALETTE.iter().collect();
    }
    let usage = |k: &str| tree_colors.iter().filter(|c| **c == k).count();
    let min = candidates.iter().map(|s| usage(s.key)).min().unwrap_or(0);
    let best: Vec<&Swatch> = candidates
        .into_iter()
        .filter(|s| usage(s.key) == min)
        .collect();
    best[rand_index(best.len()) % best.len()].key
}

/// Pick a different colour than `current`, under the same rules.
pub fn reroll_color(
    current: Option<&str>,
    avoid: &[&str],
    tree_colors: &[&str],
    rand_index: impl FnMut(usize) -> usize,
) -> &'static str {
    let mut avoid: Vec<&str> = avoid.to_vec();
    if let Some(c) = current {
        avoid.push(c);
    }
    let picked = assign_color(&avoid, tree_colors, rand_index);
    if Some(picked) == current {
        // Only possible if the palette has a single colour.
        PALETTE
            .iter()
            .map(|s| s.key)
            .find(|k| Some(*k) != current)
            .unwrap_or(picked)
    } else {
        picked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_is_distinct() {
        let mut keys: Vec<_> = PALETTE.iter().map(|s| s.key).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), PALETTE.len());
        assert_eq!(PALETTE.len(), 19);
        assert_eq!(hex("blue", false).as_deref(), Some("#0067a5"));
    }

    #[test]
    fn avoids_parent_and_siblings() {
        let avoid = ["yellow", "purple", "orange"];
        for i in 0..100 {
            let c = assign_color(&avoid, &[], |n| i % n);
            assert!(!avoid.contains(&c));
        }
    }

    #[test]
    fn prefers_least_used_in_tree() {
        // Every colour used once except "green": green must win.
        let tree: Vec<&str> = PALETTE
            .iter()
            .map(|s| s.key)
            .filter(|k| *k != "green")
            .collect();
        for i in 0..50 {
            assert_eq!(assign_color(&[], &tree, |n| i % n), "green");
        }
    }

    #[test]
    fn reuses_when_exhausted() {
        let all: Vec<&str> = PALETTE.iter().map(|s| s.key).collect();
        let c = assign_color(&all, &all, |_| 0);
        assert!(swatch(c).is_some());
    }

    #[test]
    fn reroll_changes_colour() {
        for i in 0..50 {
            assert_ne!(reroll_color(Some("red"), &[], &[], |n| i % n), "red");
        }
    }
}
