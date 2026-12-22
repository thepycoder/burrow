//! The context meter beside the model picker: how full a thread's context
//! window is ([`burrow_protocol::Thread::context`]), in words and as a
//! share of the window.

use burrow_protocol::ContextUsage;

/// How worrying the fill is: amber from 70 %, red from 90 %.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Normal,
    Warn,
    Full,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Meter {
    /// Share of the window in use, 0.0 to 1.0; None when the window is
    /// unknown (the ring then stays empty).
    pub fraction: Option<f64>,
    /// "84k of 200k tokens", or "84k tokens" without a window.
    pub label: String,
    pub level: Level,
}

pub fn meter(c: &ContextUsage) -> Meter {
    let fraction = c.fraction();
    let label = match c.window.filter(|w| *w > 0) {
        Some(w) => format!("{} of {} tokens", tokens(c.used), tokens(w)),
        None => format!("{} tokens", tokens(c.used)),
    };
    let level = match fraction {
        Some(f) if f >= 0.9 => Level::Full,
        Some(f) if f >= 0.7 => Level::Warn,
        _ => Level::Normal,
    };
    Meter {
        fraction,
        label,
        level,
    }
}

/// A token count in a few characters: "950", "84k", "1M", "1.5M".
pub fn tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 999_500 {
        format!("{}k", (n as f64 / 1_000.0).round() as u64)
    } else {
        let m = format!("{:.1}", n as f64 / 1_000_000.0);
        format!("{}M", m.trim_end_matches(".0"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cu(used: u64, window: Option<u64>) -> ContextUsage {
        ContextUsage { used, window }
    }

    #[test]
    fn labels_and_levels() {
        let m = meter(&cu(84_400, Some(200_000)));
        assert_eq!(m.label, "84k of 200k tokens");
        assert_eq!(m.level, Level::Normal);
        assert!((m.fraction.unwrap() - 0.422).abs() < 1e-9);
        assert_eq!(meter(&cu(140_000, Some(200_000))).level, Level::Warn);
        assert_eq!(meter(&cu(180_000, Some(200_000))).level, Level::Full);
        // Past the window (an estimate, a model switched to a smaller one).
        assert_eq!(meter(&cu(300_000, Some(200_000))).fraction, Some(1.0));
        let m = meter(&cu(15_389, None));
        assert_eq!(m.label, "15k tokens");
        assert_eq!((m.fraction, m.level), (None, Level::Normal));
        assert_eq!(
            meter(&cu(30_216, Some(1_048_576))).label,
            "30k of 1M tokens"
        );
    }

    #[test]
    fn token_counts() {
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(1_000), "1k");
        assert_eq!(tokens(258_400), "258k");
        assert_eq!(tokens(999_600), "1M");
        assert_eq!(tokens(1_000_000), "1M");
        assert_eq!(tokens(1_500_000), "1.5M");
    }
}
