//! Who may see what (docs/PROFILES.md). Every session is work or hobby
//! ([`Thread::work`]); some agents are cleared for work. Burrow shows an
//! agent a session's title, contents, topic or brief only when that agent is
//! cleared or the session is hobby. Everything that hands an agent text
//! about other sessions (the MCP tools, filing, topic briefs) asks
//! [`Access::may_read`].

use burrow_protocol::{Thread, backends};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    /// The agents cleared for work.
    cleared: Vec<String>,
    /// Work windows are on (`[work]` in config.toml): a session's side is
    /// its window's. Off: its agent's.
    windows: bool,
}

impl Default for Access {
    /// No `[work]` section: Copilot and Codex are cleared, no work windows.
    fn default() -> Self {
        Self::new(None, false)
    }
}

impl Access {
    pub fn new(cleared: Option<Vec<String>>, windows: bool) -> Self {
        let cleared =
            cleared.unwrap_or_else(|| backends::WORK.iter().map(|b| b.to_string()).collect());
        Self { cleared, windows }
    }

    /// Whether `backend` is cleared for work.
    pub fn cleared(&self, backend: &str) -> bool {
        self.cleared.iter().any(|b| b == backend)
    }

    /// Whether work windows are on.
    pub fn windows(&self) -> bool {
        self.windows
    }

    /// Whether an agent on `reader` may be shown a session of side `work`.
    pub fn may_read(&self, reader: &str, work: bool) -> bool {
        !work || self.cleared(reader)
    }

    /// [`Self::may_read`] for a thread.
    pub fn may_see(&self, reader: &str, t: &Thread) -> bool {
        self.may_read(reader, t.work)
    }

    /// The side of a session on `backend` started in a window of side
    /// `window` (`None`: not from a window: found on disk, or by an agent).
    /// With work windows on, the window's; otherwise, and for sessions found
    /// on disk, the agent's.
    pub fn side(&self, backend: &str, window: Option<bool>) -> bool {
        match window {
            Some(w) if self.windows => w,
            _ => self.cleared(backend),
        }
    }

    /// Whether a session of side `work` may run on `backend`.
    pub fn may_run(&self, backend: &str, work: bool) -> bool {
        self.may_read(backend, work)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_stays_with_cleared_agents() {
        let a = Access::default();
        assert!(a.may_read(backends::CODEX, true));
        assert!(a.may_read(backends::COPILOT, true));
        assert!(!a.may_read(backends::CLAUDE, true));
        assert!(!a.may_read(backends::ANTIGRAVITY, true));
        assert!(!a.may_read(backends::OPENCODE, true));
        for b in backends::ALL {
            assert!(a.may_read(b, false), "{b} reads hobby");
        }
    }

    #[test]
    fn the_side_is_the_windows_only_when_windows_are_on() {
        let off = Access::default();
        assert!(off.side(backends::CODEX, Some(false)));
        assert!(!off.side(backends::CLAUDE, Some(true)));
        let on = Access::new(None, true);
        assert!(!on.side(backends::CODEX, Some(false)));
        assert!(on.side(backends::CODEX, Some(true)));
        // Found on disk: the agent's.
        assert!(on.side(backends::CODEX, None));
        assert!(!on.side(backends::CLAUDE, None));
    }

    #[test]
    fn the_cleared_list_comes_from_the_config() {
        let a = Access::new(Some(vec!["codex".into()]), true);
        assert!(a.cleared("codex"));
        assert!(!a.cleared("copilot"));
    }
}
