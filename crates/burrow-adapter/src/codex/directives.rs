//! Codex's directives. Its prompts and skills have the model write some
//! things as `:name{attrs}` or `::name[label]{attrs}` instead of Markdown,
//! which Codex's own app draws as chips and cards:
//!
//! ```text
//! The review of :codex-file-citation{path="/abs/review.pdf" purpose="source"} is due.
//! :codex-file-citation{path="/abs/book.xlsx" artifact_kind="workbook" sheet="Q3" range="C27"}
//! ::browser-complete{title="Checked Conveyor browser access"}
//! ::created-thread{threadId="…"}
//! ::code-comment{title="[P2] Off-by-one" body="…" file="/a/foo.ts" start=10 end=11 priority=2}
//! ::page-preview{page_id="page_…"}
//! ::artifact-template{skill_name="…" skill_directory="…" display_name="…" artifact_kind="…"}
//! visualize{"path":"/abs/chart.html","mode":"wide"}
//! ```
//!
//! Anywhere else they are noise. [`render`] turns each into Markdown: a
//! file citation into a link to the file, named by its file name and the
//! place in it (`[book.xlsx, Q3!C27](/abs/book.xlsx)`), a browser activity
//! into an italic status line, a review comment into its title, a link to
//! its lines and its text. A `::name{…}` Burrow doesn't know yet shows as an
//! italic line naming it, so the next one Codex invents isn't raw text
//! either. Directives inside code, and malformed ones, are left as written.

use serde_json::Value;

/// Directives Burrow knows, after one or two colons. Any other name is
/// only taken after two colons, not straight after a word.
const KNOWN: &[&str] = &[
    "codex-file-citation",
    "browser-complete",
    "created-thread",
    "code-comment",
    "page-preview",
    "artifact-template",
    "codex-inline-vis",
];

/// `markdown` with Codex's directives as Markdown.
pub fn render(markdown: &str) -> String {
    if !markdown.contains('{') {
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
                match visual_line(line) {
                    Some(v) => out.push_str(&v),
                    None => out.push_str(&rewrite_line(line)),
                }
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

/// The visualize skill's reference, a line of its own with JSON instead of
/// attributes (`visualize{"path":"/abs/x.html","mode":"wide"}`): a link to
/// the HTML file, which opens in the browser.
fn visual_line(line: &str) -> Option<String> {
    let t = line.trim();
    let json = t.strip_prefix("visualize")?;
    if !json.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(json).ok()?;
    let path = v.get("path")?.as_str().filter(|p| !p.trim().is_empty())?;
    let title = v.get("title").and_then(Value::as_str);
    let indent = &line[..line.len() - line.trim_start().len()];
    let end = &line[line.trim_end().len()..];
    Some(format!("{indent}{}{end}", visual_link(title, path)))
}

/// `[Visual: title](path)`, named by its file when it has no title.
fn visual_link(title: Option<&str>, path: &str) -> String {
    let name = match title.filter(|t| !t.trim().is_empty()) {
        Some(t) => t.to_string(),
        None => file_name(path).to_string(),
    };
    format!("[Visual: {}]({})", escape_text(&name), escape_url(path))
}

/// Where a directive starts: its first colon, how many colons and its name.
struct Hit<'a> {
    start: usize,
    colons: usize,
    name: &'a str,
}

/// The first directive in `s`.
fn find_directive(s: &str) -> Option<Hit<'_>> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b':' {
            i += 1;
            continue;
        }
        let colons = b[i..].iter().take_while(|&&c| c == b':').count();
        let at = i + colons;
        let len = name_len(&s[at..]);
        let after_colon = i > 0 && b[i - 1] == b':';
        if !after_colon && (1..=2).contains(&colons) && len > 0 {
            let name = &s[at..at + len];
            let opens = matches!(b.get(at + len), Some(b'{' | b'['));
            let after_word = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
            if opens && (KNOWN.contains(&name) || (colons == 2 && !after_word)) {
                return Some(Hit {
                    start: i,
                    colons,
                    name,
                });
            }
        }
        i = at;
    }
    None
}

/// A directive name at the start of `s`: a lowercase letter, then letters,
/// digits and dashes.
fn name_len(s: &str) -> usize {
    let b = s.as_bytes();
    if !b.first().is_some_and(u8::is_ascii_lowercase) {
        return 0;
    }
    b.iter()
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || **c == b'-')
        .count()
}

/// One line outside a fence: directives outside inline code rewritten.
fn rewrite_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        let tick = rest.find('`');
        let hit = find_directive(rest);
        match (tick, hit) {
            (Some(t), h) if h.as_ref().is_none_or(|h| t < h.start) => {
                // An inline code span runs to the next run of as many backticks.
                let run = rest[t..].bytes().take_while(|&b| b == b'`').count();
                let after = t + run;
                let close = find_run(&rest[after..], run).map(|i| after + i + run);
                let end = close.unwrap_or(after);
                out.push_str(&rest[..end]);
                rest = &rest[end..];
            }
            (_, Some(h)) => {
                out.push_str(&rest[..h.start]);
                let start = h.start + h.colons + h.name.len();
                match directive(h.name, &rest[start..]) {
                    Some((md, used)) => {
                        out.push_str(&md);
                        rest = &rest[start + used..];
                    }
                    None => {
                        out.push_str(&rest[h.start..start]);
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

/// A directive's attributes, looked up by name; blank values count as
/// missing.
struct Attrs(Vec<(String, String)>);

impl Attrs {
    fn get(&self, k: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
    }
}

/// The rest of directive `name` after its name (`[label]{attrs}` or
/// `{attrs}`): the Markdown it becomes and the bytes it took. `None` when
/// it isn't one or lacks what it needs.
fn directive(name: &str, s: &str) -> Option<(String, usize)> {
    let mut i = 0;
    let mut label = None;
    if s.starts_with('[') {
        let end = s.find(']')?;
        label = Some(&s[1..end]).filter(|l| !l.trim().is_empty());
        i = end + 1;
    }
    let (pairs, used) = attributes(&s[i..])?;
    let a = Attrs(pairs);
    let md = match name {
        "codex-file-citation" => citation(label, &a)?,
        "browser-complete" => browser_complete(label, &a),
        "created-thread" => created_thread(&a),
        "code-comment" => code_comment(&a)?,
        "page-preview" => page_preview(label, &a)?,
        "artifact-template" => artifact_template(label, &a)?,
        "codex-inline-vis" => match a.get("path") {
            Some(p) => visual_link(label.or(a.get("title")), p),
            None => unknown(name, label, &a),
        },
        _ => unknown(name, label, &a),
    };
    Some((md, i + used))
}

/// A file Codex read or made: a link named by its file name and the place
/// in it, or by its label.
fn citation(label: Option<&str>, a: &Attrs) -> Option<String> {
    let path = a.get("path")?;
    let name = match label {
        Some(l) => l.to_string(),
        None => {
            let file = file_name(path);
            let place = match (a.get("sheet"), a.get("range"), a.get("page_number")) {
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
    Some(format!("[{}]({})", escape_text(&name), escape_url(path)))
}

/// The end of a stretch of browser work, which Codex's app shows as a
/// closed activity: an italic status line with its headline.
fn browser_complete(label: Option<&str>, a: &Attrs) -> String {
    match a.get("title").or(label) {
        Some(t) => format!("*Browser: {}*", escape_text(t.trim())),
        None => "*Browser work done*".into(),
    }
}

/// A thread Codex started with `create_thread`.
fn created_thread(a: &Attrs) -> String {
    match a.get("threadId").or(a.get("clientThreadId")) {
        Some(id) => format!("*Started a new thread* ({})", code(id)),
        None => "*Started a new thread*".into(),
    }
}

/// An inline review comment: its title in bold, a link to its lines, then
/// its text. `None` without a title or a text.
fn code_comment(a: &Attrs) -> Option<String> {
    let title = a.get("title");
    let body = a.get("body");
    if title.is_none() && body.is_none() {
        return None;
    }
    let mut out = String::new();
    if let Some(t) = title {
        let t = t.trim();
        let priority = a
            .get("priority")
            .filter(|p| p.trim().bytes().all(|b| b.is_ascii_digit()))
            .filter(|_| !t.starts_with("[P"));
        if let Some(p) = priority {
            out.push_str(&format!("**\\[P{}\\] {}**", p.trim(), escape_text(t)));
        } else {
            out.push_str(&format!("**{}**", escape_text(t)));
        }
    }
    if let Some(file) = a.get("file") {
        let start = a.get("start").map(str::trim).filter(|s| is_number(s));
        let end = a
            .get("end")
            .map(str::trim)
            .filter(|e| is_number(e) && Some(*e) != start);
        let lines = match (start, end) {
            (Some(s), Some(e)) => format!(":{s}–{e}"),
            (Some(s), None) => format!(":{s}"),
            _ => String::new(),
        };
        let dest = match start {
            Some(s) => format!("{}:{s}", escape_url(file)),
            None => escape_url(file),
        };
        let link = format!("[{}{lines}]({dest})", escape_text(file_name(file)));
        if out.is_empty() {
            out = link;
        } else {
            out.push_str(&format!(" ({link})"));
        }
    }
    if let Some(b) = body {
        let b = b.split_whitespace().collect::<Vec<_>>().join(" ");
        if out.is_empty() {
            out = b;
        } else {
            out.push_str(": ");
            out.push_str(&b);
        }
    }
    Some(out)
}

/// A page in ChatGPT's Spaces: a link to it. `None` without a page id that
/// fits in a URL.
fn page_preview(label: Option<&str>, a: &Attrs) -> Option<String> {
    let id = a.get("page_id").filter(|id| {
        id.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })?;
    let name = label.or(a.get("title")).unwrap_or("Page in ChatGPT");
    Some(format!(
        "[{}](https://chatgpt.com/space/{id})",
        escape_text(name)
    ))
}

/// A template the template-creator skill made: its name, linked to the
/// skill's folder.
fn artifact_template(label: Option<&str>, a: &Attrs) -> Option<String> {
    let name = label.or(a.get("display_name")).or(a.get("skill_name"))?;
    Some(match a.get("skill_directory") {
        Some(dir) => format!("*Template:* [{}]({})", escape_text(name), escape_url(dir)),
        None => format!("*Template: {}*", escape_text(name)),
    })
}

/// A directive Burrow doesn't know: its name and title in italics, or a
/// link when it names a path.
fn unknown(name: &str, label: Option<&str>, a: &Attrs) -> String {
    let mut kind = name.replace('-', " ");
    if let Some(first) = kind.get(..1) {
        kind.replace_range(..1, &first.to_ascii_uppercase());
    }
    let title = a.get("title").or(label);
    let text = match title {
        Some(t) => format!("{kind}: {}", t.trim()),
        None => kind,
    };
    match a.get("path") {
        Some(p) => format!("[{}]({})", escape_text(&text), escape_url(p)),
        None => format!("*{}*", escape_text(&text)),
    }
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The last part of a path.
fn file_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

/// `s` as an inline code span, fenced by more backticks than it holds.
fn code(s: &str) -> String {
    let longest = s.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if s.starts_with('`') || s.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{s}{pad}{fence}")
}

/// `{key="value" key='value' key=value}`: its pairs and length. A quoted
/// value may hold its quote escaped with a backslash.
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
        let value = match *b.get(i)? {
            q @ (b'"' | b'\'') => {
                let mut v = String::new();
                let mut j = i + 1;
                loop {
                    let c = *b.get(j)?;
                    if c == q {
                        break;
                    }
                    if c == b'\\' && matches!(b.get(j + 1), Some(&n) if n == q || n == b'\\') {
                        v.push(b[j + 1] as char);
                        j += 2;
                        continue;
                    }
                    let ch = s[j..].chars().next()?;
                    v.push(ch);
                    j += ch.len_utf8();
                }
                i = j + 1;
                v
            }
            _ => {
                let v = i;
                while i < b.len() && b[i] != b'}' && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                s[v..i].to_string()
            }
        };
        pairs.push((key, value));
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
    use super::render;

    #[test]
    fn an_output_file_becomes_a_link() {
        assert_eq!(
            render(
                r#":codex-file-citation{path="/home/v/Projects/zymofix/Zymofix ELN technical walkthrough.pptx" purpose="output"}"#
            ),
            "[Zymofix ELN technical walkthrough.pptx](/home/v/Projects/zymofix/Zymofix%20ELN%20technical%20walkthrough.pptx)"
        );
    }

    #[test]
    fn a_source_in_a_sentence() {
        assert_eq!(
            render(
                "The review of :codex-file-citation{path=\"/a/review.pdf\" purpose=\"source\"} is due Friday.\n"
            ),
            "The review of [review.pdf](/a/review.pdf) is due Friday.\n"
        );
    }

    #[test]
    fn places_in_the_file() {
        assert_eq!(
            render(
                r#":codex-file-citation{path="/a/book.xlsx" purpose="source" artifact_kind="workbook" sheet="Revenue Model" range="C27"}"#
            ),
            "[book.xlsx, Revenue Model!C27](/a/book.xlsx)"
        );
        assert_eq!(
            render(
                r#":codex-file-citation{path="/a/r.docx" purpose="source" artifact_kind="document" page_number="4"}"#
            ),
            "[r.docx, p. 4](/a/r.docx)"
        );
    }

    #[test]
    fn labels_single_quotes_and_two_colons() {
        assert_eq!(
            render("::codex-file-citation[the deck]{path='/a/d (v2).pptx'}"),
            "[the deck](/a/d%20%28v2%29.pptx)"
        );
        assert_eq!(
            render(":codex-file-citation{path=/a/x_y.md}"),
            r"[x\_y.md](/a/x_y.md)"
        );
    }

    #[test]
    fn several_in_one_reply() {
        let md = "- :codex-file-citation{path=\"/d/a.pdf\" purpose=\"source\"}\n- :codex-file-citation{path=\"/d/b.pdf\" purpose=\"source\"}\n\nDone.";
        assert_eq!(
            render(md),
            "- [a.pdf](/d/a.pdf)\n- [b.pdf](/d/b.pdf)\n\nDone."
        );
    }

    #[test]
    fn code_is_left_alone() {
        let md = "Write `:codex-file-citation{path=\"/x\"}` like so:\n\n```text\n:codex-file-citation{path=\"/x\"}\n::browser-complete{title=\"Did it\"}\nvisualize{\"path\":\"/v.html\"}\n```\nthen :codex-file-citation{path=\"/x\"} and `::browser-complete{title=\"x\"}`";
        assert_eq!(
            render(md),
            "Write `:codex-file-citation{path=\"/x\"}` like so:\n\n```text\n:codex-file-citation{path=\"/x\"}\n::browser-complete{title=\"Did it\"}\nvisualize{\"path\":\"/v.html\"}\n```\nthen [x](/x) and `::browser-complete{title=\"x\"}`"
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
            ":::browser-complete{title=\"x\"}",
            "::code-comment{priority=1}",
            "::page-preview{page_id=\"a b\"}",
            "::page-preview{}",
            "::browser-complete{title=\"never closed}",
            "no directives here {at all}",
        ] {
            assert_eq!(render(md), md, "{md:?}");
        }
        assert_eq!(
            render("codex-file-citation is the name: :codex-file-citation{path=\"/b\"}"),
            "codex-file-citation is the name: [b](/b)"
        );
    }

    #[test]
    fn an_unclosed_code_fence_keeps_the_rest() {
        let md = "```\n:codex-file-citation{path=\"/x\"}";
        assert_eq!(render(md), md);
        // A lone backtick opens no code span.
        assert_eq!(
            render("one ` tick :codex-file-citation{path=\"/x\"}"),
            "one ` tick [x](/x)"
        );
    }

    /// Both as Codex wrote them (2026-12-17 and 2026-12-21), each a whole
    /// commentary message.
    #[test]
    fn browser_work_done_is_a_status_line() {
        assert_eq!(
            render(r#"::browser-complete{title="Checked Conveyor browser access"}"#),
            "*Browser: Checked Conveyor browser access*"
        );
        assert_eq!(
            render(r#"::browser-complete{title="Checked browser availability"}"#),
            "*Browser: Checked browser availability*"
        );
        assert_eq!(
            render(r#"::browser-complete{title="Stopped browser work"}"#),
            "*Browser: Stopped browser work*"
        );
        assert_eq!(render("::browser-complete{}"), "*Browser work done*");
        assert_eq!(
            render(r#"::browser-complete{title="Read the *_docs_*"}"#),
            r"*Browser: Read the \*\_docs\_\**"
        );
    }

    #[test]
    fn a_created_thread() {
        assert_eq!(
            render("Queued it.\n\n::created-thread{threadId=\"01a2b3\"}\n"),
            "Queued it.\n\n*Started a new thread* (`01a2b3`)\n"
        );
        assert_eq!(
            render("::created-thread{clientThreadId=\"c-9\"}"),
            "*Started a new thread* (`c-9`)"
        );
    }

    /// Codex's own example from its instructions.
    #[test]
    fn a_code_comment() {
        assert_eq!(
            render(
                r#"::code-comment{title="[P2] Off-by-one" body="Loop iterates past the end when length is 0." file="/path/to/foo.ts" start=10 end=11 priority=2}"#
            ),
            r"**\[P2\] Off-by-one** ([foo.ts:10–11](/path/to/foo.ts:10)): Loop iterates past the end when length is 0."
        );
        assert_eq!(
            render(
                r#"::code-comment{title="Leaks the handle" body="Never closed on the \"error\" path." file="src/my file.rs" start=7 end=7 priority=1}"#
            ),
            r#"**\[P1\] Leaks the handle** ([my file.rs:7](src/my%20file.rs:7)): Never closed on the "error" path."#
        );
        assert_eq!(
            render(r#"::code-comment{title="Nit" body="Two   spaced	words." file="/a.rs"}"#),
            "**Nit** ([a.rs](/a.rs)): Two spaced words."
        );
        // Each line is read on its own: a comment can't run across lines.
        let md = "::code-comment{title=\"Nit\" body=\"Two\nlines.\"}";
        assert_eq!(render(md), md);
        assert_eq!(render(r#"::code-comment{body="Just this."}"#), "Just this.");
    }

    #[test]
    fn a_page_preview() {
        assert_eq!(
            render(r#"::page-preview{page_id="page_ddf17a9647bc81918aca63be88c55279"}"#),
            "[Page in ChatGPT](https://chatgpt.com/space/page_ddf17a9647bc81918aca63be88c55279)"
        );
        assert_eq!(
            render(r#"::page-preview[How the ELN works]{page_id="page_1"}"#),
            "[How the ELN works](https://chatgpt.com/space/page_1)"
        );
    }

    #[test]
    fn an_artifact_template() {
        assert_eq!(
            render(
                r#"::artifact-template{skill_name="board-deck" skill_directory="/home/v/.codex/skills/board-deck" display_name="Board deck" artifact_kind="presentation"}"#
            ),
            "*Template:* [Board deck](/home/v/.codex/skills/board-deck)"
        );
        assert_eq!(
            render(r#"::artifact-template{skill_name="memo"}"#),
            "*Template: memo*"
        );
    }

    #[test]
    fn a_visual() {
        assert_eq!(
            render("Revenue dips in Q3.\n\nvisualize{\"path\":\"/w/revenue-by-quarter.html\"}\n"),
            "Revenue dips in Q3.\n\n[Visual: revenue-by-quarter.html](/w/revenue-by-quarter.html)\n"
        );
        assert_eq!(
            render(r#"visualize{"path":"/w/cal.html","mode":"wide","title":"December"}"#),
            "[Visual: December](/w/cal.html)"
        );
        assert_eq!(
            render(r#"::codex-inline-vis{path="/w/x.html"}"#),
            "[Visual: x.html](/w/x.html)"
        );
        for md in [
            "visualize{not json}",
            "visualize{\"mode\":\"wide\"}",
            "We visualize{\"path\":\"/x\"} inline",
        ] {
            assert_eq!(render(md), md, "{md:?}");
        }
    }

    #[test]
    fn unknown_ones_name_themselves() {
        assert_eq!(
            render(r#"::deploy-finished{title="Shipped to staging" env="stg"}"#),
            "*Deploy finished: Shipped to staging*"
        );
        assert_eq!(render("::git-stage{cwd=\"/r\"}"), "*Git stage*");
        assert_eq!(
            render(r#"::report-ready[Weekly report]{path="/r/w.pdf"}"#),
            "[Report ready: Weekly report](/r/w.pdf)"
        );
    }

    /// Unknown names only after two colons, not after a word, so prose and
    /// code outside backticks stay as they are.
    #[test]
    fn unknown_ones_need_two_colons_on_their_own() {
        for md in [
            "Note: see :foo{x}",
            "a::foo{x}",
            "std::collections{x}",
            "time 12:30{x}",
            "use ::{a, b}",
            "::Upper{x}",
            "::name without braces",
        ] {
            assert_eq!(render(md), md, "{md:?}");
        }
    }
}
