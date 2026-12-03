//! Path links in the chat window (REVIEW-SPEC §7): `path:line`,
//! `path:start-end` and `path` in assistant replies become links that ask
//! the review window to reveal the file (`UiIntent::Reveal`).
//!
//! The reply's Markdown is rewritten before rendering: a reference in a code
//! span or a bare `path:line` gets wrapped as `[…](burrow-reveal:…)`. Only
//! text is inserted, so highlight ranges (byte offsets into the original)
//! map over with [`Linked::map`].

/// The link scheme the chat window handles itself.
pub const SCHEME: &str = "burrow-reveal:";

/// A file reference: a path and the line (or first line of a range).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRef {
    pub path: String,
    pub line: Option<u32>,
}

/// Parses `path`, `path:12` or `path:12-20` (also `path#L12`). A path has a
/// `/` or a file extension with a letter, and none of the characters that
/// make it prose, a URL or markup.
pub fn parse_ref(s: &str) -> Option<PathRef> {
    let s = s.trim();
    if s.is_empty() || s.len() > 400 || s.contains("://") {
        return None;
    }
    let (path, line) = split_line(s);
    if !is_path(path) {
        return None;
    }
    Some(PathRef {
        path: path.to_string(),
        line,
    })
}

fn split_line(s: &str) -> (&str, Option<u32>) {
    if let Some((p, l)) = s.rsplit_once("#L") {
        let first = l.split('-').next().unwrap_or("");
        if let Ok(n) = first.trim_start_matches('L').parse::<u32>() {
            return (p, Some(n));
        }
    }
    if let Some((p, l)) = s.rsplit_once(':') {
        let first = l.split('-').next().unwrap_or("");
        let range_ok = l
            .split('-')
            .all(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit()));
        if range_ok && let Ok(n) = first.parse::<u32>() {
            // `path:12:5` (line and column): the line.
            if let Some((p2, l2)) = p.rsplit_once(':')
                && let Ok(n2) = l2.parse::<u32>()
            {
                return (p2, Some(n2));
            }
            return (p, Some(n).filter(|n| *n > 0));
        }
    }
    (s, None)
}

fn is_path(p: &str) -> bool {
    if p.is_empty() || p.starts_with('-') || p.ends_with('/') {
        return false;
    }
    let ok_char = |c: char| c.is_alphanumeric() || "_-./~@+".contains(c);
    if !p.chars().all(ok_char) {
        return false;
    }
    // Not `..`, `.` or `1.2.3`.
    let name = p.rsplit('/').next().unwrap_or(p);
    let ext = name
        .rsplit_once('.')
        .filter(|(stem, e)| !stem.is_empty() && !e.is_empty() && e.len() <= 12);
    let has_ext = ext.is_some_and(|(_, e)| e.chars().any(|c| c.is_ascii_alphabetic()));
    let has_dir = p.contains('/') && p.chars().any(|c| c.is_alphabetic());
    has_ext || has_dir
}

/// The link target for a reference.
pub fn url(r: &PathRef) -> String {
    match r.line {
        Some(n) => format!("{SCHEME}{}:{n}", r.path),
        None => format!("{SCHEME}{}", r.path),
    }
}

/// The reference a [`url`] names.
pub fn parse_url(url: &str) -> Option<PathRef> {
    parse_ref(url.strip_prefix(SCHEME)?)
}

/// Rewritten Markdown and what was inserted where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linked {
    pub text: String,
    /// (byte offset in the original, bytes inserted there), in order.
    pub inserts: Vec<(usize, usize)>,
}

impl Linked {
    /// An original byte range in the rewritten text: text inserted at its
    /// start moves it (a link opening there), text at its end doesn't.
    pub fn map(&self, r: std::ops::Range<usize>) -> std::ops::Range<usize> {
        let shift = |x: usize, incl: bool| -> usize {
            x + self
                .inserts
                .iter()
                .filter(|(p, _)| if incl { *p <= x } else { *p < x })
                .map(|(_, n)| n)
                .sum::<usize>()
        };
        shift(r.start, true)..shift(r.end, false).max(shift(r.start, true))
    }
}

/// Wraps the file references of `md` in links; `None` when there are none.
/// Fenced code blocks are left alone; so are existing links.
pub fn linkify(md: &str) -> Option<Linked> {
    let mut wraps: Vec<(usize, usize, PathRef)> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut at = 0;
    for line in md.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if indent <= 3 {
            let run = |c: char| t.chars().take_while(|&x| x == c).count();
            for c in ['`', '~'] {
                let n = run(c);
                if n >= 3 {
                    match fence {
                        None => fence = Some((c, n)),
                        Some((fc, fnn)) if fc == c && n >= fnn && t[n..].trim().is_empty() => {
                            fence = None
                        }
                        _ => {}
                    }
                }
            }
            if run('`') >= 3 || run('~') >= 3 {
                continue;
            }
        }
        if fence.is_some() {
            continue;
        }
        scan_line(line, start, &mut wraps);
    }
    if wraps.is_empty() {
        return None;
    }
    let mut text = String::with_capacity(md.len() + wraps.len() * 40);
    let mut inserts = Vec::new();
    let mut last = 0;
    for (s, e, r) in wraps {
        text.push_str(&md[last..s]);
        text.push('[');
        inserts.push((s, 1));
        text.push_str(&md[s..e]);
        let tail = format!("]({})", url(&r));
        inserts.push((e, tail.len()));
        text.push_str(&tail);
        last = e;
    }
    text.push_str(&md[last..]);
    Some(Linked { text, inserts })
}

/// Finds references on one line (outside fences): code spans holding one,
/// and bare `path:line` tokens.
fn scan_line(line: &str, base: usize, out: &mut Vec<(usize, usize, PathRef)>) {
    let b = line.as_bytes();
    let mut i = 0;
    let mut plain_from = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let n = b[i..].iter().take_while(|&&c| c == b'`').count();
            // The matching closing run of exactly n backticks.
            let mut j = i + n;
            let mut close = None;
            while j < b.len() {
                if b[j] == b'`' {
                    let m = b[j..].iter().take_while(|&&c| c == b'`').count();
                    if m == n {
                        close = Some(j);
                        break;
                    }
                    j += m;
                } else {
                    j += 1;
                }
            }
            let Some(c) = close else {
                break;
            };
            bare(&line[plain_from..i], base + plain_from, out);
            let inner = &line[i + n..c];
            let in_link = i > 0 && b[i - 1] == b'[' || line[c + n..].starts_with("](");
            if !in_link && let Some(r) = parse_ref(inner) {
                out.push((base + i, base + c + n, r));
            }
            i = c + n;
            plain_from = i;
        } else {
            i += 1;
        }
    }
    bare(&line[plain_from.min(line.len())..], base + plain_from, out);
}

/// Bare `path:line` tokens (a line number is required outside code spans).
fn bare(s: &str, base: usize, out: &mut Vec<(usize, usize, PathRef)>) {
    if !s.contains(':') {
        return;
    }
    let mut i = 0;
    for tok in s.split_inclusive(|c: char| c.is_whitespace()) {
        let start = i;
        i += tok.len();
        let word = tok.trim_end();
        let lead = word.len() - word.trim_start_matches(['(', '"', '\'']).len();
        let core = word[lead..].trim_end_matches(['.', ',', ';', ')', '"', '\'', '!', '?']);
        let core = core.trim_end_matches(':');
        if core.is_empty()
            || core.contains(['[', ']', '(', ')', '<', '>', '*', '`'])
            || !core.contains(':')
        {
            continue;
        }
        if let Some(r) = parse_ref(core).filter(|r| r.line.is_some()) {
            let s0 = base + start + lead;
            out.push((s0, s0 + core.len(), r));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(p: &str, l: Option<u32>) -> Option<PathRef> {
        Some(PathRef {
            path: p.into(),
            line: l,
        })
    }

    #[test]
    fn references() {
        assert_eq!(parse_ref("src/main.rs:42"), r("src/main.rs", Some(42)));
        assert_eq!(parse_ref("src/main.rs:42-50"), r("src/main.rs", Some(42)));
        assert_eq!(parse_ref("lib.rs"), r("lib.rs", None));
        assert_eq!(parse_ref("crates/x/src"), r("crates/x/src", None));
        assert_eq!(parse_ref("a.rs:3:7"), r("a.rs", Some(3)));
        assert_eq!(parse_ref("/abs/file.py#L9"), r("/abs/file.py", Some(9)));
        assert_eq!(parse_ref("1.2.3"), None);
        assert_eq!(parse_ref("foo"), None);
        assert_eq!(parse_ref("https://x.io/a.rs"), None);
        assert_eq!(parse_ref("let x = 1;"), None);
        assert_eq!(parse_ref("e.g."), None);
    }

    #[test]
    fn linkify_spans_and_bare_refs() {
        let md = "See `src/a.rs:10` and src/b.rs:3, not `foo()`.\n```\nsrc/c.rs:1\n```\n";
        let l = linkify(md).unwrap();
        assert_eq!(
            l.text,
            "See [`src/a.rs:10`](burrow-reveal:src/a.rs:10) and [src/b.rs:3](burrow-reveal:src/b.rs:3), not `foo()`.\n```\nsrc/c.rs:1\n```\n"
        );
        // "and" keeps its place in the text.
        let and = md.find("and").unwrap();
        let m = l.map(and..and + 3);
        assert_eq!(&l.text[m], "and");
        // A range over the code span covers the link text.
        let s = md.find('`').unwrap();
        let m = l.map(s..s + "`src/a.rs:10`".len());
        assert_eq!(&l.text[m], "`src/a.rs:10`");
        assert!(linkify("no refs here: none").is_none());
        assert!(linkify("[`a.rs`](http://x)").is_none());
    }

    #[test]
    fn urls_round_trip() {
        let p = PathRef {
            path: "src/x.rs".into(),
            line: Some(4),
        };
        assert_eq!(parse_url(&url(&p)), Some(p));
    }
}
