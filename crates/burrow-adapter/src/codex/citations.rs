//! Codex's file citations. Its skills (PDF, slides, spreadsheets) tell the
//! model to name a file it read or made as a directive instead of a link:
//!
//! ```text
//! The review of :codex-file-citation{path="/abs/review.pdf" purpose="source"} is due.
//! :codex-file-citation{path="/abs/deck.pptx" purpose="output"}
//! :codex-file-citation{path="/abs/book.xlsx" artifact_kind="workbook" sheet="Q3" range="C27"}
//! ```
//!
//! Codex's own app draws these as file chips; anywhere else they are noise.
//! [`links`] turns each into a Markdown link to the file, named by its file
//! name and the place in it (`[book.xlsx, Q3!C27](/abs/book.xlsx)`), which
//! Burrow opens like any other file link. Directives inside code are left
//! as written.

/// The directive's name, after one or two colons.
const NAME: &str = "codex-file-citation";

/// `markdown` with its file citations as Markdown links.
pub fn links(markdown: &str) -> String {
    if !markdown.contains(NAME) {
        return markdown.to_string();
    }
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<(u8, usize)> = None;
    for line in markdown.split_inclusive('\n') {
        let opens = fence_marker(line);
        match (fence, opens) {
            (Some((c, n)), Some((c2, n2))) if c == c2 && n2 >= n && closes(line) => {
                fence = None;
            }
            (Some(_), _) => {}
            (None, Some(f)) => fence = Some(f),
            (None, None) => {
                out.push_str(&rewrite_line(line));
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

/// A line opening or closing a code fence: its character and length.
fn fence_marker(line: &str) -> Option<(u8, usize)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let c = *t.as_bytes().first()?;
    if c != b'`' && c != b'~' {
        return None;
    }
    let n = t.bytes().take_while(|&b| b == c).count();
    (n >= 3).then_some((c, n))
}

/// A closing fence has nothing after its run of backticks or tildes.
fn closes(line: &str) -> bool {
    let t = line.trim();
    t.trim_start_matches(['`', '~']).is_empty()
}

/// One line outside a fence: citations outside inline code rewritten.
fn rewrite_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        let tick = rest.find('`');
        let cite = rest.match_indices(NAME).find_map(|(i, _)| {
            let colons = rest[..i].bytes().rev().take_while(|&b| b == b':').count();
            (1..=2).contains(&colons).then_some(i - colons)
        });
        match (tick, cite) {
            (Some(t), c) if c.is_none_or(|c| t < c) => {
                // An inline code span runs to the next run of as many backticks.
                let run = rest[t..].bytes().take_while(|&b| b == b'`').count();
                let after = t + run;
                let close = find_run(&rest[after..], run).map(|i| after + i + run);
                let end = close.unwrap_or(after);
                out.push_str(&rest[..end]);
                rest = &rest[end..];
            }
            (_, Some(c)) => {
                out.push_str(&rest[..c]);
                let colons = rest[c..].bytes().take_while(|&b| b == b':').count();
                let start = c + colons + NAME.len();
                match directive(&rest[start..]) {
                    Some((link, used)) => {
                        out.push_str(&link);
                        rest = &rest[start + used..];
                    }
                    None => {
                        out.push_str(&rest[c..start]);
                        rest = &rest[start..];
                    }
                }
            }
            _ => {
                out.push_str(rest);
                return out;
            }
        }
    }
}

/// Where a run of exactly `n` backticks starts in `s`.
fn find_run(s: &str, n: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let run = b[i..].iter().take_while(|&&c| c == b'`').count();
            if run == n {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// The rest of a directive after its name (`[label]{attrs}` or `{attrs}`):
/// the link it becomes and the bytes it took. `None` when it isn't one or
/// names no path.
fn directive(s: &str) -> Option<(String, usize)> {
    let mut i = 0;
    let mut label = None;
    if s.starts_with('[') {
        let end = s.find(']')?;
        label = Some(&s[1..end]).filter(|l| !l.trim().is_empty());
        i = end + 1;
    }
    let (attrs, used) = attributes(&s[i..])?;
    let get = |k: &str| {
        attrs
            .iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
    };
    let path = get("path")?;
    let name = match label {
        Some(l) => l.to_string(),
        None => {
            let file = path
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(path);
            let place = match (get("sheet"), get("range"), get("page_number")) {
                (Some(s), Some(r), _) => Some(format!("{s}!{r}")),
                (Some(s), None, _) => Some(s.to_string()),
                (None, Some(r), _) => Some(r.to_string()),
                (None, None, Some(p)) => Some(format!("p. {p}")),
                _ => None,
            };
            match place {
                Some(p) => format!("{file}, {p}"),
                None => file.to_string(),
            }
        }
    };
    Some((
        format!("[{}]({})", escape_text(&name), escape_url(path)),
        i + used,
    ))
}

/// `{key="value" key='value' key=value}`: its pairs and length.
fn attributes(s: &str) -> Option<(Vec<(String, String)>, usize)> {
    let b = s.as_bytes();
    if b.first() != Some(&b'{') {
        return None;
    }
    let mut pairs = Vec::new();
    let mut i = 1;
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        match b.get(i)? {
            b'}' => return Some((pairs, i + 1)),
            b'\n' => return None,
            _ => {}
        }
        let k = i;
        while i < b.len() && !matches!(b[i], b'=' | b'}' | b'\n') && !b[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = s[k..i].to_string();
        if b.get(i) != Some(&b'=') {
            pairs.push((key, String::new()));
            continue;
        }
        i += 1;
        let value = match b.get(i)? {
            q @ (b'"' | b'\'') => {
                let end = i + 1 + s[i + 1..].find(*q as char)?;
                let v = &s[i + 1..end];
                i = end + 1;
                v
            }
            _ => {
                let v = i;
                while i < b.len() && b[i] != b'}' && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                &s[v..i]
            }
        };
        pairs.push((key, value.to_string()));
    }
}

/// Link text with Markdown's own characters escaped.
fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '[' | ']' | '*' | '_' | '`' | '<' | '>') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A path as a link destination: what would end it or be read as Markdown
/// percent-encoded (the link handler decodes it again).
fn escape_url(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            ' ' => out.push_str("%20"),
            '%' => out.push_str("%25"),
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '\\' => out.push_str("%5C"),
            c if c.is_control() => out.push_str(&format!("%{:02X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::links;

    #[test]
    fn an_output_file_becomes_a_link() {
        assert_eq!(
            links(
                r#":codex-file-citation{path="/home/v/Projects/zymofix/Zymofix ELN technical walkthrough.pptx" purpose="output"}"#
            ),
            "[Zymofix ELN technical walkthrough.pptx](/home/v/Projects/zymofix/Zymofix%20ELN%20technical%20walkthrough.pptx)"
        );
    }

    #[test]
    fn a_source_in_a_sentence() {
        assert_eq!(
            links(
                "The review of :codex-file-citation{path=\"/a/review.pdf\" purpose=\"source\"} is due Friday.\n"
            ),
            "The review of [review.pdf](/a/review.pdf) is due Friday.\n"
        );
    }

    #[test]
    fn places_in_the_file() {
        assert_eq!(
            links(
                r#":codex-file-citation{path="/a/book.xlsx" purpose="source" artifact_kind="workbook" sheet="Revenue Model" range="C27"}"#
            ),
            "[book.xlsx, Revenue Model!C27](/a/book.xlsx)"
        );
        assert_eq!(
            links(
                r#":codex-file-citation{path="/a/r.docx" purpose="source" artifact_kind="document" page_number="4"}"#
            ),
            "[r.docx, p. 4](/a/r.docx)"
        );
    }

    #[test]
    fn labels_single_quotes_and_two_colons() {
        assert_eq!(
            links("::codex-file-citation[the deck]{path='/a/d (v2).pptx'}"),
            "[the deck](/a/d%20%28v2%29.pptx)"
        );
        assert_eq!(
            links(":codex-file-citation{path=/a/x_y.md}"),
            r"[x\_y.md](/a/x_y.md)"
        );
    }

    #[test]
    fn several_in_one_reply() {
        let md = "- :codex-file-citation{path=\"/d/a.pdf\" purpose=\"source\"}\n- :codex-file-citation{path=\"/d/b.pdf\" purpose=\"source\"}\n\nDone.";
        assert_eq!(
            links(md),
            "- [a.pdf](/d/a.pdf)\n- [b.pdf](/d/b.pdf)\n\nDone."
        );
    }

    #[test]
    fn code_is_left_alone() {
        let md = "Write `:codex-file-citation{path=\"/x\"}` like so:\n\n```text\n:codex-file-citation{path=\"/x\"}\n```\nthen :codex-file-citation{path=\"/x\"}";
        assert_eq!(
            links(md),
            "Write `:codex-file-citation{path=\"/x\"}` like so:\n\n```text\n:codex-file-citation{path=\"/x\"}\n```\nthen [x](/x)"
        );
    }

    #[test]
    fn broken_ones_stay_as_written() {
        for md in [
            ":codex-file-citation{...}",
            ":codex-file-citation{purpose=\"output\"}",
            ":codex-file-citation{path=\"/a\n\"}",
            "codex-file-citation{path=\"/a\"}",
            ":::codex-file-citation{path=\"/a\"}",
            "no citations here",
        ] {
            assert_eq!(links(md), md, "{md:?}");
        }
        assert_eq!(
            links("codex-file-citation is the name: :codex-file-citation{path=\"/b\"}"),
            "codex-file-citation is the name: [b](/b)"
        );
    }

    #[test]
    fn an_unclosed_code_fence_keeps_the_rest() {
        let md = "```\n:codex-file-citation{path=\"/x\"}";
        assert_eq!(links(md), md);
        // A lone backtick opens no code span.
        assert_eq!(
            links("one ` tick :codex-file-citation{path=\"/x\"}"),
            "one ` tick [x](/x)"
        );
    }
}
