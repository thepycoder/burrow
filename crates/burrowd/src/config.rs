//! Data directory and `config.toml` (listen address + access token).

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

/// Loads `<data_dir>/config.toml`, creating it with a fresh token on first
/// run. Returns `(config, created)`.
pub fn load_or_create(data_dir: &Path) -> Result<(FileConfig, bool)> {
    std::fs::create_dir_all(data_dir).with_context(|| format!("create {}", data_dir.display()))?;
    let path = data_dir.join("config.toml");
    if path.exists() {
        let raw = std::fs::read_to_string(&path)?;
        let cfg: FileConfig =
            toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        return Ok((cfg, false));
    }
    let cfg = FileConfig {
        token: new_token(),
        listen: default_listen(),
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
}
