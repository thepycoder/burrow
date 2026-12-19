//! Data directory and `config.toml` (listen address, access token, and the
//! optional `[dictation]`, `[copilot]`, `[codex]`, `[antigravity]`,
//! `[opencode]` and `[work]` sections).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_LISTEN: &str = "127.0.0.1:7878";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileConfig {
    /// Required on the WebSocket (`/ws?token=...`).
    pub token: String,
    /// Default listen address; `--listen` overrides.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Speech to text for the dictation button. Absent: detected from the
    /// environment (see `dictation::resolve`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dictation: Option<DictationConfig>,
    /// The GitHub Copilot backend. Absent: on, with `copilot` found on PATH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copilot: Option<CopilotSection>,
    /// The Codex backend. Absent: on, with `codex` found on PATH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<CodexSection>,
    /// The Google Antigravity backend. Absent: on, with `agy` found on PATH
    /// (or in ~/.local/bin, where its installer puts it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity: Option<AntigravitySection>,
    /// The OpenCode backend. Absent: on, with `opencode` found on PATH (or
    /// in ~/.opencode/bin, where its installer puts it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode: Option<OpencodeSection>,
    /// Reads how much of each agent's quota is used from its account
    /// (Claude, Codex, Copilot, Antigravity). Absent: on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<bool>,
    /// Work windows (docs/PROFILES.md). Absent: none, and a session's side
    /// follows its agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<WorkSection>,
}

/// `[work]` in `config.toml`: turns on work windows (`burrow --work`), in
/// which everything started is work, whatever the agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkSection {
    /// The agents cleared for work: the only ones a work window offers, and
    /// the only ones Burrow shows work sessions to. Default: Copilot and
    /// Codex (`backends::WORK`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<String>>,
}

impl FileConfig {
    /// Who may see what, from the `[work]` section.
    pub fn access(&self) -> crate::access::Access {
        crate::access::Access::new(
            self.work.as_ref().and_then(|w| w.agents.clone()),
            self.work.is_some(),
        )
    }
}

/// `[copilot]` in `config.toml`: where the daemon finds the GitHub Copilot
/// CLI when it starts from the desktop launcher (which may not see the
/// shell profile's PATH), or `enabled = false` to turn the backend off.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CopilotSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The `copilot` binary; `BURROW_COPILOT_BIN` and `--copilot-bin` win.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<PathBuf>,
}

/// `[codex]` in `config.toml`: where the daemon finds the Codex CLI, or
/// `enabled = false` to turn the backend off (as `[copilot]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The `codex` binary; `BURROW_CODEX_BIN` and `--codex-bin` win.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<PathBuf>,
}

/// `[antigravity]` in `config.toml`: where the daemon finds the
/// Antigravity CLI (`agy`), or `enabled = false` to turn the backend off
/// (as `[copilot]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AntigravitySection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The `agy` binary; `BURROW_AGY_BIN` and `--agy-bin` win.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<PathBuf>,
}

/// `[opencode]` in `config.toml`: where the daemon finds `opencode`, or
/// `enabled = false` to turn the backend off (as `[copilot]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpencodeSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The `opencode` binary; `BURROW_OPENCODE_BIN` and `--opencode-bin` win.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<PathBuf>,
}

/// `[dictation]` in `config.toml`. Every field is optional; a field set here
/// wins over the environment. The file is the place for a key when the
/// daemon starts from the desktop launcher, which may not see the shell
/// profile's variables (the file is readable by its owner only).
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DictationConfig {
    /// `false` turns dictation off even when an API key is around.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Base URL of an OpenAI-compatible API, e.g. `https://api.mistral.ai/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Name of the environment variable that holds the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

/// Leaves the key out, so the config can be logged.
impl std::fmt::Debug for DictationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DictationConfig")
            .field("enabled", &self.enabled)
            .field("url", &self.url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .field("api_key_env", &self.api_key_env)
            .finish()
    }
}

fn default_listen() -> String {
    DEFAULT_LISTEN.to_string()
}

/// `$BURROW_DATA_DIR`, else `<XDG data dir>/burrow` (e.g. ~/.local/share/burrow).
pub fn default_data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("BURROW_DATA_DIR") {
        return PathBuf::from(d);
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("burrow")
}

pub fn new_token() -> String {
    use rand::Rng;
    let bytes: [u8; 24] = rand::thread_rng().r#gen();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Loads `<data_dir>/config.toml`, if there is one.
pub fn load(data_dir: &Path) -> Result<Option<FileConfig>> {
    let path = data_dir.join("config.toml");
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)?;
    let cfg = toml::from_str(&raw).map_err(|e| parse_error(&path, &raw, &e))?;
    Ok(Some(cfg))
}

/// Where and why the file doesn't parse, without the offending text: toml's
/// own message quotes the line, which may be `[dictation]`'s `api_key`, and
/// `doctor` output and the service log get pasted around.
fn parse_error(path: &Path, raw: &str, e: &toml::de::Error) -> anyhow::Error {
    let at = e.span().map_or_else(String::new, |span| {
        let before = &raw[..span.start.min(raw.len())];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let line = before.matches('\n').count() + 1;
        let column = before[line_start..].chars().count() + 1;
        format!(" at line {line}, column {column}")
    });
    anyhow::anyhow!(
        "parse {}{at}: {}",
        path.display(),
        without_value(e.message())
    )
}

/// serde's "invalid type: string \"…\", expected a boolean" names the value
/// it found: keep only its kind.
fn without_value(message: &str) -> String {
    for lead in ["invalid type: ", "invalid value: "] {
        if let Some((found, expected)) = message
            .strip_prefix(lead)
            .and_then(|rest| rest.rsplit_once(", expected"))
        {
            let kind = found.split(['"', '`']).next().unwrap_or_default().trim();
            return format!("{lead}{kind}, expected{expected}");
        }
    }
    message.to_string()
}

/// Loads `<data_dir>/config.toml`, creating it with a fresh token on first
/// run. Returns `(config, created)`.
pub fn load_or_create(data_dir: &Path) -> Result<(FileConfig, bool)> {
    std::fs::create_dir_all(data_dir).with_context(|| format!("create {}", data_dir.display()))?;
    if let Some(cfg) = load(data_dir)? {
        return Ok((cfg, false));
    }
    let cfg = FileConfig {
        token: new_token(),
        listen: default_listen(),
        dictation: None,
        copilot: None,
        codex: None,
        antigravity: None,
        opencode: None,
        usage: None,
        work: None,
    };
    save(data_dir, &cfg)?;
    Ok((cfg, true))
}

pub fn save(data_dir: &Path, cfg: &FileConfig) -> Result<()> {
    let path = data_dir.join("config.toml");
    std::fs::write(&path, toml::to_string_pretty(cfg)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Terminal QR code (two rows per character) for opening the UI on a phone.
pub fn qr(text: &str) -> String {
    use qrcode::render::unicode;
    match qrcode::QrCode::new(text.as_bytes()) {
        Ok(code) => code.render::<unicode::Dense1x2>().quiet_zone(true).build(),
        Err(e) => format!("(could not render QR code: {e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once() {
        let d = tempfile::tempdir().unwrap();
        let (a, created) = load_or_create(d.path()).unwrap();
        assert!(created);
        assert_eq!(a.token.len(), 48);
        let (b, created) = load_or_create(d.path()).unwrap();
        assert!(!created);
        assert_eq!(a, b);
        assert!(qr("http://x/?token=1").contains('█') || qr("x").contains('▀'));
    }

    #[test]
    fn copilot_section() {
        let cfg: FileConfig =
            toml::from_str("token = \"t\"\n\n[copilot]\nenabled = false\nbin = \"/opt/copilot\"\n")
                .unwrap();
        let c = cfg.copilot.clone().unwrap();
        assert_eq!(c.enabled, Some(false));
        assert_eq!(c.bin.as_deref(), Some(Path::new("/opt/copilot")));
        let plain: FileConfig = toml::from_str("token = \"t\"\n").unwrap();
        assert!(plain.copilot.is_none());
        assert!(!toml::to_string(&plain).unwrap().contains("copilot"));
        let cfg: FileConfig =
            toml::from_str("token = \"t\"\n\n[codex]\nenabled = false\nbin = \"/opt/codex\"\n")
                .unwrap();
        let c = cfg.codex.clone().unwrap();
        assert_eq!(c.enabled, Some(false));
        assert_eq!(c.bin.as_deref(), Some(Path::new("/opt/codex")));
        assert!(plain.codex.is_none());
        assert!(!toml::to_string(&plain).unwrap().contains("codex"));
    }

    #[test]
    fn dictation_section_roundtrips() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("config.toml"),
            "token = \"t\"\n\n[dictation]\nurl = \"https://api.mistral.ai/v1\"\napi_key = \"secret\"\n",
        )
        .unwrap();
        let (cfg, _) = load_or_create(d.path()).unwrap();
        let dict = cfg.dictation.clone().unwrap();
        assert_eq!(dict.url.as_deref(), Some("https://api.mistral.ai/v1"));
        assert_eq!(dict.enabled, None);
        assert!(
            !format!("{dict:?}").contains("secret"),
            "Debug hides the key"
        );
        // `token --rotate` saves the file again: the section survives.
        save(d.path(), &cfg).unwrap();
        assert_eq!(load(d.path()).unwrap().unwrap(), cfg);
        // No section: none written.
        let (plain, _) = load_or_create(tempfile::tempdir().unwrap().path()).unwrap();
        assert!(!toml::to_string(&plain).unwrap().contains("dictation"));
    }

    #[test]
    fn parse_errors_never_quote_the_file() {
        let d = tempfile::tempdir().unwrap();
        for (section, line) in [
            ("[dictation]\napi_key = sk-proj-SECRET", 4),
            ("[dictation]\nenabled = \"sk-SECRET\"", 4),
            ("dictation = \"sk-SECRET\"", 3),
        ] {
            std::fs::write(
                d.path().join("config.toml"),
                format!("token = \"t\"\n\n{section}\n"),
            )
            .unwrap();
            let e = format!("{:#}", load(d.path()).unwrap_err());
            assert!(!e.contains("SECRET"), "{e}");
            assert!(e.contains(&format!("at line {line}, column ")), "{e}");
        }
    }
}
