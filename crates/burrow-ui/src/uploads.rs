//! Pasted images, kept where the daemon keeps uploads: one per
//! `<data dir>/uploads/<ULID>/pasted-<n>.png`. Every session reads that
//! folder without a permission prompt, and the daemon prunes its folders
//! by the time their ULID name carries.

use std::hash::{BuildHasher, RandomState};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Burrow's data folder, as the daemon resolves it: `$BURROW_DATA_DIR`, or
/// `burrow` in the platform's data folder.
pub fn data_dir() -> Option<PathBuf> {
    std::env::var_os("BURROW_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join("burrow")))
}

/// Writes `png` to a fresh folder under `uploads` and returns its path.
pub fn save_png(uploads: &Path, png: &[u8], now: SystemTime) -> io::Result<PathBuf> {
    let ms = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let folder = uploads.join(ulid(ms as u64, random()));
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(format!("pasted-{}.png", ms % 100_000));
    std::fs::write(&path, png)?;
    Ok(path)
}

/// A ULID: 48 bits of milliseconds, then 80 random bits, in Crockford base32.
fn ulid(ms: u64, random: u128) -> String {
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let n = (u128::from(ms & 0xFFFF_FFFF_FFFF) << 80) | (random & ((1 << 80) - 1));
    (0..26)
        .rev()
        .map(|i| ALPHABET[((n >> (i * 5)) & 31) as usize] as char)
        .collect()
}

fn random() -> u128 {
    let a = RandomState::new().hash_one(SystemTime::now());
    let b = RandomState::new().hash_one(a);
    (u128::from(a) << 64) | u128::from(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ulid_encodes_time_first() {
        assert_eq!(ulid(0, 0), "0".repeat(26));
        // The ULID spec's example timestamp.
        assert!(ulid(1_469_918_176_385, 0).starts_with("01ARYZ6S41"));
        assert_eq!(ulid(0, u128::MAX).len(), 26);
    }

    #[test]
    fn saves_each_paste_in_its_own_folder() {
        let dir = std::env::temp_dir().join(format!("burrow-ui-uploads-{}", std::process::id()));
        let now = SystemTime::now();
        let a = save_png(&dir, b"png", now).unwrap();
        let b = save_png(&dir, b"png", now).unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read(&a).unwrap(), b"png");
        assert!(
            a.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("pasted-")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
