//! What `burrowd remote-up` prints for the desktop app that runs it over
//! SSH (see `burrowd::remote`): one line, [`MARK`] then a [`Report`] as JSON.

use serde::{Deserialize, Serialize};

/// Marks the report line among whatever the host's shell prints.
pub const MARK: &str = "BURROW-REMOTE ";
/// Where uploaded builds live on a host, under its home folder.
pub const BIN_DIR: &str = ".local/share/burrow/bin";
/// Prefix of an uploaded build's file name (`burrowd-<hash>`).
pub const BIN_PREFIX: &str = "burrowd-";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// [`crate::PROTOCOL_VERSION`] of the binary that reported.
    pub protocol: u32,
    /// The address the daemon listens on (what a tunnel forwards to).
    pub listen: String,
    pub token: String,
    /// Whether this call started the daemon (else one was running).
    pub started: bool,
    /// The running daemon's program when it isn't the reporting one (the
    /// host's own install), else `None`.
    #[serde(default)]
    pub foreign: Option<String>,
    /// The host's name for itself.
    #[serde(default)]
    pub host: String,
    pub backends: Vec<Backend>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Backend {
    /// One of [`crate::backends::ALL`].
    pub name: String,
    /// The program it would run.
    pub bin: String,
    pub installed: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub signed_in: Option<bool>,
    #[serde(default)]
    pub problems: Vec<String>,
}

impl Report {
    /// The report in `output` (the line after [`MARK`]), if any.
    pub fn find(output: &str) -> Option<Report> {
        output
            .lines()
            .find_map(|l| l.trim_start().strip_prefix(MARK))
            .and_then(|json| serde_json::from_str(json).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn found_among_shell_noise() {
        let out = "Welcome to Ubuntu\n\nBURROW-REMOTE {\"protocol\":2,\"listen\":\"127.0.0.1:7878\",\"token\":\"t\",\"started\":true,\"backends\":[{\"name\":\"claude\",\"bin\":\"claude\",\"installed\":false}]}\nbye\n";
        let r = Report::find(out).unwrap();
        assert_eq!(r.listen, "127.0.0.1:7878");
        assert!(r.started && r.foreign.is_none());
        assert_eq!(r.backends[0].name, "claude");
        assert!(Report::find("no report").is_none());
    }
}
