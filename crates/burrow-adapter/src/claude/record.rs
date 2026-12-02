//! A typed parse of one session record that reads only what a session
//! summary needs, borrowing strings from the line where it can, and looks
//! inside `message` only for `user` records.
//!
//! Building a `serde_json::Value` for every line was most of the cost of
//! listing sessions. To give the same answers as that full parse, this
//! accepts and rejects exactly the lines `serde_json::from_str::<Value>`
//! does: values it doesn't keep are still walked through `deserialize_any`
//! (as `Value` is built) rather than skipped as `IgnoredAny`, which is more
//! lenient. So a lone surrogate escape, a number out of range or nesting
//! deeper than serde_json's limit still makes the whole line invalid. A key
//! that appears twice keeps its last value, as in `Value`.

use std::borrow::Cow;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};

use super::transcript::PromptBlocks;

/// The top-level fields of a record that a summary uses. A field that is
/// missing or of another JSON type is `None`.
#[derive(Default)]
pub(crate) struct Head<'a> {
    pub rtype: Option<Cow<'a, str>>,
    pub uuid: Option<Cow<'a, str>>,
    pub parent_uuid: Option<Cow<'a, str>>,
    pub logical_parent_uuid: Option<Cow<'a, str>>,
    pub timestamp: Option<Cow<'a, str>>,
    pub cwd: Option<Cow<'a, str>>,
    pub custom_title: Option<Cow<'a, str>>,
    pub is_sidechain: Option<bool>,
    pub is_meta: Option<bool>,
    pub is_compact_summary: Option<bool>,
    /// `message.content` of a `user` record.
    pub content: Option<UserContent<'a>>,
    /// `message` was walked without keeping its content, because `type`
    /// said this isn't a user record (until a later `type` key said it is).
    content_skipped: bool,
}

pub(crate) enum UserContent<'a> {
    Text(Cow<'a, str>),
    Blocks(PromptBlocks),
}

impl<'a> Head<'a> {
    /// `None` for a line that isn't a JSON object.
    pub fn parse(line: &'a str) -> Option<Self> {
        let head = parse(line, false)?;
        if head.content_skipped && head.rtype.as_deref() == Some("user") {
            return parse(line, true);
        }
        Some(head)
    }
}

fn parse(line: &str, keep_content: bool) -> Option<Head<'_>> {
    let mut de = serde_json::Deserializer::from_str(line);
    let head = HeadSeed { keep_content }.deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(head)
}

/// Visitor methods for the JSON scalars a visitor doesn't want: the value
/// has already been parsed (and validated) when they are called.
macro_rules! other_scalars {
    ($value:expr) => {
        fn visit_bool<E: Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_i64<E: Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_u64<E: Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_f64<E: Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
            Ok($value)
        }
    };
}

fn skip_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element_seed(Any)?.is_some() {}
    Ok(())
}

fn skip_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_key_seed(Any)?.is_some() {
        map.next_value_seed(Any)?;
    }
    Ok(())
}

/// Any value, walked as `Value` would be and then dropped.
#[derive(Clone, Copy)]
struct Any;

impl<'de> DeserializeSeed<'de> for Any {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Any {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    other_scalars!(());
    fn visit_str<E: Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
        skip_seq(seq)
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
        skip_map(map)
    }
}

/// A string, borrowed unless it had escapes; `None` for other types.
struct Str;

impl<'de> DeserializeSeed<'de> for Str {
    type Value = Option<Cow<'de, str>>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Str {
    type Value = Option<Cow<'de, str>>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    other_scalars!(None);
    fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(Some(Cow::Borrowed(v)))
    }
    fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Some(Cow::Owned(v.to_owned())))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        skip_seq(seq).map(|_| None)
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        skip_map(map).map(|_| None)
    }
}

/// A boolean; `None` for other types.
struct Bool;

impl<'de> DeserializeSeed<'de> for Bool {
    type Value = Option<bool>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Bool {
    type Value = Option<bool>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_bool<E: Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Some(v))
    }
    fn visit_i64<E: Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        skip_seq(seq).map(|_| None)
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        skip_map(map).map(|_| None)
    }
}

/// A map key, matched against the names a visitor reads without copying it.
struct Key(&'static [&'static str]);

impl<'de> DeserializeSeed<'de> for Key {
    /// Index into the names, or their count for any other key.
    type Value = usize;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<usize, D::Error> {
        d.deserialize_identifier(self)
    }
}

impl<'de> Visitor<'de> for Key {
    type Value = usize;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a map key")
    }
    fn visit_str<E: Error>(self, v: &str) -> Result<usize, E> {
        Ok(self.0.iter().position(|k| *k == v).unwrap_or(self.0.len()))
    }
}

const HEAD_KEYS: &[&str] = &[
    "type",
    "uuid",
    "parentUuid",
    "logicalParentUuid",
    "timestamp",
    "cwd",
    "customTitle",
    "isSidechain",
    "isMeta",
    "isCompactSummary",
    "message",
];

struct HeadSeed {
    keep_content: bool,
}

impl<'de> DeserializeSeed<'de> for HeadSeed {
    type Value = Head<'de>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Head<'de>, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for HeadSeed {
    type Value = Head<'de>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Head<'de>, A::Error> {
        let mut h = Head::default();
        while let Some(k) = map.next_key_seed(Key(HEAD_KEYS))? {
            match k {
                0 => h.rtype = map.next_value_seed(Str)?,
                1 => h.uuid = map.next_value_seed(Str)?,
                2 => h.parent_uuid = map.next_value_seed(Str)?,
                3 => h.logical_parent_uuid = map.next_value_seed(Str)?,
                4 => h.timestamp = map.next_value_seed(Str)?,
                5 => h.cwd = map.next_value_seed(Str)?,
                6 => h.custom_title = map.next_value_seed(Str)?,
                7 => h.is_sidechain = map.next_value_seed(Bool)?,
                8 => h.is_meta = map.next_value_seed(Bool)?,
                9 => h.is_compact_summary = map.next_value_seed(Bool)?,
                10 => {
                    // Claude Code writes `type` before `message`, so the
                    // content of other records is only walked, not kept.
                    let keep = self.keep_content || h.rtype.as_deref().is_none_or(|t| t == "user");
                    h.content_skipped = !keep;
                    h.content = if keep {
                        map.next_value_seed(Message)?
                    } else {
                        map.next_value_seed(Any)?;
                        None
                    };
                }
                _ => map.next_value_seed(Any)?,
            }
        }
        Ok(h)
    }
}

/// `message`, keeping only its `content`.
struct Message;

impl<'de> DeserializeSeed<'de> for Message {
    type Value = Option<UserContent<'de>>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Message {
    type Value = Option<UserContent<'de>>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    other_scalars!(None);
    fn visit_str<E: Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        skip_seq(seq).map(|_| None)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut content = None;
        while let Some(k) = map.next_key_seed(Key(&["content"]))? {
            if k == 0 {
                content = map.next_value_seed(Content)?;
            } else {
                map.next_value_seed(Any)?;
            }
        }
        Ok(content)
    }
}

/// `message.content`: a string, or blocks folded into prompt text.
struct Content;

impl<'de> DeserializeSeed<'de> for Content {
    type Value = Option<UserContent<'de>>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Content {
    type Value = Option<UserContent<'de>>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    other_scalars!(None);
    fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(Some(UserContent::Text(Cow::Borrowed(v))))
    }
    fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Some(UserContent::Text(Cow::Owned(v.to_owned()))))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut blocks = PromptBlocks::default();
        while let Some((kind, text)) = seq.next_element_seed(Block)? {
            blocks.add(kind.as_deref(), text.as_deref());
        }
        Ok(Some(UserContent::Blocks(blocks)))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        skip_map(map).map(|_| None)
    }
}

/// One content block: its `type` and `text`.
struct Block;

type BlockFields<'de> = (Option<Cow<'de, str>>, Option<Cow<'de, str>>);

impl<'de> DeserializeSeed<'de> for Block {
    type Value = BlockFields<'de>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Block {
    type Value = BlockFields<'de>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    other_scalars!((None, None));
    fn visit_str<E: Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok((None, None))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        skip_seq(seq).map(|_| (None, None))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let (mut kind, mut text) = (None, None);
        while let Some(k) = map.next_key_seed(Key(&["type", "text"]))? {
            match k {
                0 => kind = map.next_value_seed(Str)?,
                1 => text = map.next_value_seed(Str)?,
                _ => map.next_value_seed(Any)?,
            }
        }
        Ok((kind, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// The full parse's view of the same fields.
    fn via_value(line: &str) -> Option<(Option<String>, Option<String>, Option<bool>)> {
        let v: Value = serde_json::from_str(line).ok()?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        Some((
            s("type"),
            s("uuid"),
            v.get("isSidechain").and_then(Value::as_bool),
        ))
    }

    fn via_head(line: &str) -> Option<(Option<String>, Option<String>, Option<bool>)> {
        let h = Head::parse(line)?;
        // A non-object line is valid JSON with none of the fields.
        Some((
            h.rtype.map(Cow::into_owned),
            h.uuid.map(Cow::into_owned),
            h.is_sidechain,
        ))
    }

    #[test]
    fn accepts_and_rejects_lines_like_value() {
        let lines = [
            r#"{"type":"user","uuid":"a","isSidechain":false}"#,
            r#"{"type":"user","uuid":"ab","isSidechain":true}"#,
            // Lone surrogates: IgnoredAny would accept these, Value doesn't.
            r#"{"type":"assistant","uuid":"a","message":{"content":[{"type":"text","text":"\ud83c"}]}}"#,
            r#"{"type":"assistant","uuid":"a","x":"\udfed"}"#,
            // A valid pair, and an escaped backslash before a lookalike.
            r#"{"type":"assistant","uuid":"a","x":"🏭 \\ud83c"}"#,
            // Numbers out of range.
            r#"{"type":"assistant","uuid":"a","x":1e999}"#,
            r#"{"type":"assistant","uuid":"a","x":-1e400}"#,
            r#"{"type":"assistant","uuid":"a","x":123456789012345678901234567890}"#,
            // Wrong types for the fields read.
            r#"{"type":5,"uuid":{"a":1},"isSidechain":"true"}"#,
            r#"{"uuid":null,"type":["user"],"isSidechain":null}"#,
            // Duplicate keys: the last one wins.
            r#"{"type":"user","type":"assistant","uuid":"a","uuid":"b"}"#,
            // Not objects.
            r#"["user","a"]"#,
            r#""user""#,
            "42",
            // Invalid JSON.
            r#"{"type":"user","uuid":"a""#,
            r#"{"type":"user"} trailing"#,
            r#"{"type":"user","x":"\q"}"#,
        ];
        for line in lines {
            let value = via_value(line);
            let head = via_head(line);
            let valid_object = serde_json::from_str::<Value>(line).is_ok_and(|v| v.is_object());
            assert_eq!(head.is_some(), valid_object, "{line}");
            if valid_object {
                assert_eq!(head, value, "{line}");
            }
        }
    }

    #[test]
    fn nesting_deeper_than_serde_json_allows_is_rejected() {
        let deep = |n: usize| {
            format!(
                r#"{{"type":"user","uuid":"a","x":{}1{}}}"#,
                "[".repeat(n),
                "]".repeat(n)
            )
        };
        for n in [10, 126, 127, 128, 200] {
            let line = deep(n);
            assert_eq!(
                Head::parse(&line).is_some(),
                serde_json::from_str::<Value>(&line).is_ok(),
                "depth {n}"
            );
        }
    }

    #[test]
    fn reads_user_content_even_when_type_comes_late() {
        let text = |line: &str| match Head::parse(line).unwrap().content {
            Some(UserContent::Text(t)) => Some(t.into_owned()),
            Some(UserContent::Blocks(b)) => Some(b.classify().1),
            None => None,
        };
        assert_eq!(
            text(r#"{"type":"user","message":{"content":"hi"}}"#).as_deref(),
            Some("hi")
        );
        assert_eq!(
            text(r#"{"message":{"content":[{"text":"a","type":"text"},{"type":"text","text":"b"}]},"type":"user"}"#)
                .as_deref(),
            Some("a\n\nb")
        );
        // An assistant record's content isn't kept...
        assert!(text(r#"{"type":"assistant","message":{"content":"x"}}"#).is_none());
        // ...unless a later duplicate `type` makes it a user record.
        assert_eq!(
            text(r#"{"type":"assistant","message":{"content":"x"},"type":"user"}"#).as_deref(),
            Some("x")
        );
    }
}
