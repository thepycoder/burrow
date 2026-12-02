//! Record uuids numbered 0, 1, 2... so the active chain can be walked with
//! array lookups instead of hashing strings. Claude Code's canonical
//! lowercase uuids are packed into 128 bits; anything else is kept as text.

use super::fxhash::FxHashMap;

/// No node: a root's parent, or no record yet.
pub(crate) const NONE: u32 = u32::MAX;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Uuid(u128),
    Other(Box<str>),
}

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` in lowercase hex, as a number.
/// Other spellings (uppercase, braces) stay text, so two different strings
/// never share a key.
fn canonical(s: &str) -> Option<u128> {
    let b = s.as_bytes();
    if b.len() != 36 {
        return None;
    }
    let mut v: u128 = 0;
    for (i, &c) in b.iter().enumerate() {
        let digit = match (i, c) {
            (8 | 13 | 18 | 23, b'-') => continue,
            (8 | 13 | 18 | 23, _) => return None,
            (_, b'0'..=b'9') => c - b'0',
            (_, b'a'..=b'f') => c - b'a' + 10,
            _ => return None,
        };
        v = v << 4 | u128::from(digit);
    }
    Some(v)
}

fn key(s: &str) -> Key {
    canonical(s).map_or_else(|| Key::Other(s.into()), Key::Uuid)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Uuids {
    ids: FxHashMap<Key, u32>,
}

impl Uuids {
    /// The number of `uuid`; a uuid not seen before gets the next one, so
    /// callers can keep per-uuid data in a `Vec`.
    pub fn intern(&mut self, uuid: &str) -> u32 {
        let next = self.ids.len() as u32;
        *self.ids.entry(key(uuid)).or_insert(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_uuids_in_order_of_first_sight() {
        let mut u = Uuids::default();
        let a = "54f59b0e-1c2d-4e5f-8a9b-0c1d2e3f4a5b";
        assert_eq!(u.intern(a), 0);
        assert_eq!(u.intern("u1"), 1);
        assert_eq!(u.intern(a), 0);
        // Same digits in uppercase are a different string, so another uuid.
        assert_eq!(u.intern(&a.to_uppercase()), 2);
        assert_eq!(u.intern("u1"), 1);
        assert_eq!(u.intern("u2"), 3);
        assert_eq!(canonical("54f59b0e-1c2d-4e5f-8a9b-0c1d2e3f4a5"), None);
        assert_eq!(canonical("54f59b0e11c2d-4e5f-8a9b-0c1d2e3f4a5b"), None);
        assert_eq!(
            canonical("00000000-0000-0000-0000-0000000000ff"),
            Some(0xff)
        );
    }
}
