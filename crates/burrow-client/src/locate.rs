//! Map a rendered-text selection back to byte offsets in the Markdown source.
//!
//! Toolkits report selections in *rendered* text (Markdown syntax gone,
//! inline code padded, blocks joined by newlines); anchors are stored as
//! byte offsets into the *source* (SPEC §4). This module projects the source
//! through pulldown-cmark's offset iterator — the parser and options Rune's
//! Markdown uses (`rune-kit/src/markdown/parser.rs`: strikethrough, tables,
//! tasklists) — into visible text with a per-byte source map, then finds the
//! selected text in it.
//!
//! Matching ignores whitespace differences and Rune's inline-code padding
//! characters. When the selected text occurs more than once, `hint` (a source
//! byte offset the toolkit believes the selection starts near — e.g. the
//! start of the top-level block the first selected element belongs to, see
//! [`top_level_blocks`]) picks the nearest occurrence.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// Rune pads inline code with these; they are not in the source.
const PADDING: &[char] = &['\u{202f}', '\u{2066}', '\u{2069}', '\u{200b}'];

pub fn options() -> Options {
    Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS
}

/// Visible characters of a Markdown document, each with the source range it
/// came from. Whitespace runs are collapsed to one `' '` and blocks are
/// separated by a single `' '` too (selections that cross blocks arrive joined
/// with newlines; both normalize to a space).
#[derive(Debug, Clone, Default)]
pub struct Projection {
    pub chars: Vec<char>,
    pub map: Vec<Range<usize>>,
}

impl Projection {
    pub fn new(src: &str) -> Self {
        let mut p = Projection::default();
        let push = |p: &mut Projection, c: char, r: Range<usize>| {
            if c.is_whitespace() || PADDING.contains(&c) {
                if c.is_whitespace() && p.chars.last().is_some_and(|l| *l != ' ') {
                    p.chars.push(' ');
                    p.map.push(r);
                }
            } else {
                p.chars.push(c);
                p.map.push(r);
            }
        };
        for (ev, range) in Parser::new_ext(src, options()).into_offset_iter() {
            match ev {
                Event::Text(t) | Event::Code(t) | Event::InlineMath(t) | Event::DisplayMath(t) => {
                    let raw = &src[range.clone()];
                    // Verbatim text maps char by char; code spans have their
                    // backticks around the text; escapes/entities fall back to
                    // mapping every char to the whole range.
                    let base = if raw == &*t {
                        Some(range.start)
                    } else {
                        raw.find(&*t).map(|i| range.start + i)
                    };
                    match base {
                        Some(b) => {
                            for (i, c) in t.char_indices() {
                                push(&mut p, c, b + i..b + i + c.len_utf8());
                            }
                        }
                        None => {
                            for c in t.chars() {
                                push(&mut p, c, range.clone());
                            }
                        }
                    }
                }
                Event::SoftBreak | Event::HardBreak => push(&mut p, ' ', range),
                // A nested list starts right after its parent item's text,
                // with no paragraph end between them in a tight list; Rune
                // shows (and selects) them on separate lines.
                Event::Start(Tag::List(_) | Tag::Item) => {
                    push(&mut p, ' ', range.start..range.start)
                }
                Event::End(
                    TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::Item
                    | TagEnd::CodeBlock
                    | TagEnd::TableCell
                    | TagEnd::BlockQuote(_),
                ) => push(&mut p, ' ', range.end..range.end),
                _ => {}
            }
        }
        p
    }
}

fn normalize(s: &str) -> Vec<char> {
    let mut out: Vec<char> = Vec::new();
    for c in s.chars() {
        if PADDING.contains(&c) {
            continue;
        }
        if c.is_whitespace() {
            if out.last().is_some_and(|l| *l != ' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    while out.last() == Some(&' ') {
        out.pop();
    }
    out
}

/// Source byte range of a selection whose rendered text is `selected`.
/// Returns `None` if the text can't be found.
///
/// Rune writes the list items a selection covers as Markdown, each line
/// that starts an item beginning with its marker (`- `, `1. `, `  - `,
/// `- [x] `). Markers aren't visible text, so such a selection is matched
/// again without them; the text as given is tried first, so a code line
/// that really starts with `- ` still matches as it is.
pub fn locate(src: &str, selected: &str, hint: Option<usize>) -> Option<Range<usize>> {
    locate_text(src, selected, hint).or_else(|| {
        let bare = strip_list_markers(selected)?;
        locate_text(src, &bare, hint)
    })
}

/// `selected` without the list (and quote) markers at the start of its
/// lines; `None` when it has none.
fn strip_list_markers(selected: &str) -> Option<String> {
    let mut changed = false;
    let lines: Vec<&str> = selected
        .split('\n')
        .map(|line| match strip_marker(line) {
            Some(rest) => {
                changed = true;
                rest
            }
            None => line,
        })
        .collect();
    changed.then(|| lines.join("\n"))
}

/// What follows a line's quote and list markers (`> `, `- `, `* `, `+ `,
/// `12. `, `3) `, then an optional task box `[ ] ` / `[x] `).
fn strip_marker(line: &str) -> Option<&str> {
    let mut t = line.trim_start();
    let mut quoted = false;
    while let Some(rest) = t.strip_prefix("> ") {
        t = rest.trim_start();
        quoted = true;
    }
    let item = if let Some(rest) = t.strip_prefix(['-', '*', '+']) {
        rest.strip_prefix(' ')
    } else {
        let digits = t.bytes().take_while(u8::is_ascii_digit).count();
        (1..=9)
            .contains(&digits)
            .then(|| t[digits..].strip_prefix(['.', ')']))
            .flatten()
            .and_then(|rest| rest.strip_prefix(' '))
    };
    match item {
        Some(rest) => Some(
            ["[ ] ", "[x] ", "[X] "]
                .iter()
                .find_map(|b| rest.strip_prefix(b))
                .unwrap_or(rest),
        ),
        None => quoted.then_some(t),
    }
}

fn locate_text(src: &str, selected: &str, hint: Option<usize>) -> Option<Range<usize>> {
    let needle = normalize(selected);
    if needle.is_empty() {
        return None;
    }
    let proj = Projection::new(src);
    let hay = &proj.chars;
    if needle.len() > hay.len() {
        return None;
    }
    let hits: Vec<usize> = (0..=hay.len() - needle.len())
        .filter(|&i| hay[i..i + needle.len()] == needle[..])
        .collect();
    let i = match hint {
        Some(h) => *hits
            .iter()
            .min_by_key(|&&i| (proj.map[i].start as i64 - h as i64).abs())?,
        None => *hits.first()?,
    };
    let start = proj.map[i].start;
    let end = proj.map[i + needle.len() - 1].end;
    (start < end).then_some(start..end)
}

/// Source byte offset of the character at `offset` (a byte offset into
/// `element_text`, as a toolkit's text hit-test reports it) inside a rendered
/// text element whose whole text is `element_text`. Used to map a click on a
/// highlight back to the source (SPEC §6.3). `hint` works as in [`locate`].
pub fn locate_point(
    src: &str,
    element_text: &str,
    offset: usize,
    hint: Option<usize>,
) -> Option<usize> {
    let range = locate(src, element_text, hint)?;
    let offset = offset.min(element_text.len());
    let offset = (0..=offset)
        .rev()
        .find(|&i| element_text.is_char_boundary(i))
        .unwrap_or(0);
    // Visible chars before the point, counted the way the projection does
    // (padding dropped, whitespace runs collapsed, leading whitespace trimmed).
    let mut before: Vec<char> = Vec::new();
    for c in element_text[..offset].chars() {
        if PADDING.contains(&c) {
            continue;
        }
        if c.is_whitespace() {
            if before.last().is_some_and(|l| *l != ' ') {
                before.push(' ');
            }
        } else {
            before.push(c);
        }
    }
    let proj = Projection::new(src);
    let first = proj.map.iter().position(|r| r.start >= range.start)?;
    let last = proj.map.iter().rposition(|r| r.end <= range.end)?;
    let i = (first + before.len()).min(last);
    Some(proj.map[i].start)
}

/// The sources of the images in `src` (`![alt](source)`) that are files on
/// the agent's machine, each once, in order.
pub fn local_images(src: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // Cheap test first: few messages have any.
    if !src.contains("![") {
        return out;
    }
    for ev in Parser::new_ext(src, options()) {
        if let Event::Start(Tag::Image { dest_url, .. }) = ev
            && burrow_protocol::file_link::is_local_image(&dest_url)
            && !out.iter().any(|o| **o == *dest_url)
        {
            out.push(dest_url.into_string());
        }
    }
    out
}

/// Local image files referenced in `src` outside inline Markdown images
/// (`![alt](source)`): Markdown links `[label](path.png)`, inline code
/// `` `path.png` ``, and bare paths in normal text (outside code blocks).
/// Each unique path once, in order, excluding paths already shown inline.
pub fn referenced_images(src: &str) -> Vec<String> {
    use burrow_protocol::file_link::{
        MAX_REFERENCED_IMAGES, image_paths_in_code, image_paths_in_text, is_local_image,
        is_local_image_ref, local_image_key, may_have_image,
    };

    if !may_have_image(src) {
        return Vec::new();
    }
    let mut inline_keys: Vec<String> = Vec::new();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut code_block = 0usize;
    let mut in_image = 0usize;
    let mut in_link = 0usize;
    let push = |out: &mut Vec<(String, String)>, candidate: &str| {
        if out.len() >= MAX_REFERENCED_IMAGES || !is_local_image_ref(candidate) {
            return;
        }
        let Some(key) = local_image_key(candidate) else {
            return;
        };
        if !out.iter().any(|(k, _)| k == &key) {
            out.push((key, candidate.to_string()));
        }
    };
    for ev in Parser::new_ext(src, options()) {
        match ev {
            Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock) => code_block += 1,
            Event::End(TagEnd::CodeBlock | TagEnd::HtmlBlock) => {
                code_block = code_block.saturating_sub(1);
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                in_image += 1;
                if is_local_image(&dest_url)
                    && let Some(key) = local_image_key(&dest_url)
                    && !inline_keys.contains(&key)
                {
                    inline_keys.push(key);
                }
            }
            Event::End(TagEnd::Image) => in_image = in_image.saturating_sub(1),
            Event::Start(Tag::Link { dest_url, .. }) => {
                if code_block == 0 && in_image == 0 {
                    push(&mut out, &dest_url);
                }
                in_link += 1;
            }
            Event::End(TagEnd::Link) => in_link = in_link.saturating_sub(1),
            Event::Code(t) if code_block == 0 && in_image == 0 && in_link == 0 => {
                for p in image_paths_in_code(&t) {
                    push(&mut out, &p);
                }
            }
            Event::Text(t) if code_block == 0 && in_image == 0 && in_link == 0 => {
                for p in image_paths_in_text(&t) {
                    push(&mut out, &p);
                }
            }
            _ => {}
        }
    }
    out.into_iter()
        .filter(|(k, _)| !inline_keys.contains(k))
        .map(|(_, src)| src)
        .collect()
}

/// Source ranges of the top-level blocks (Rune keys them `b0`, `b1`, ...).
pub fn top_level_blocks(src: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    for (ev, range) in Parser::new_ext(src, options()).into_offset_iter() {
        match ev {
            Event::Start(tag) => {
                if depth == 0
                    && !matches!(
                        tag,
                        Tag::Emphasis
                            | Tag::Strong
                            | Tag::Strikethrough
                            | Tag::Link { .. }
                            | Tag::Image { .. }
                    )
                {
                    out.push(range);
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            Event::Rule if depth == 0 => out.push(range),
            Event::Html(_) if depth == 0 => out.push(range),
            _ => {}
        }
    }
    out
}

/// Top-level block index from a Rune element path such as `".../md-<id>/b3/i0/b0"`:
/// the first `b<n>` segment after `root_key`.
pub fn block_index_from_path(path: &str, root_key: &str) -> Option<usize> {
    let after = path.split(root_key).nth(1)?;
    after
        .split('/')
        .find_map(|seg| seg.strip_prefix('b').and_then(|n| n.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "## Overview\n\nThis reply exercises the renderer: **bold**, *italic*, `inline code` and a [link](https://example.com).\n\n- First point\n- Second point\n\n```rust\nfn main() {}\n```\n\n| Col | Meaning |\n|---|---|\n| fork | a new session |\n";

    fn q(src: &str, r: Range<usize>) -> &str {
        &src[r]
    }

    #[test]
    fn local_images_of_a_message() {
        let md = "![a](/w/a.png) and ![b](https://x.org/b.png)\n\n- ![c][r]\n\n\
                  ![again](/w/a.png) `![no](n.png)`\n\n[r]: <out/c d.jpg>";
        assert_eq!(local_images(md), ["/w/a.png", "out/c d.jpg"]);
        assert!(local_images("no pictures").is_empty());
    }

    #[test]
    fn referenced_images_of_a_message() {
        let md = "See [plot](file:///tmp/plot.png), `out/render.webp`, and /tmp/bare.jpg.\n\n\
                  Already inline: ![inline](/tmp/in.png) and [dup](file:///tmp/in.png).\n\n\
                  Ignored: [web](https://x.org/a.png), [fake.png](https://x.org/page), \
                  `*.png`, `.png`, `code.rs`.\n\n\
                  ```sh\ncp /tmp/in-code-block.png /tmp/other.png\n```";
        assert_eq!(
            referenced_images(md),
            ["file:///tmp/plot.png", "out/render.webp", "/tmp/bare.jpg"]
        );
        // Same path via file:// and bare path deduplicates.
        assert_eq!(
            referenced_images("[a](file:///tmp/a%20b.png) and `/tmp/a b.png`"),
            ["file:///tmp/a%20b.png"]
        );
        // Linked image inside a web link is excluded (same as html.rs).
        assert!(referenced_images("[![a](b.png)](https://l)").is_empty());
        assert!(referenced_images("no pictures here").is_empty());
    }

    #[test]
    fn plain_text() {
        let r = locate(DOC, "exercises the renderer", None).unwrap();
        assert_eq!(q(DOC, r), "exercises the renderer");
    }

    #[test]
    fn across_inline_markup() {
        // Rendered: "bold, italic" — source has the markers inside.
        let r = locate(DOC, "bold, italic", None).unwrap();
        assert_eq!(q(DOC, r), "bold**, *italic");
        // Inline code with Rune's padding characters.
        let sel = "\u{202f}\u{202f}\u{2066}inline code\u{2069}\u{202f}\u{202f} and a link";
        let r = locate(DOC, sel, None).unwrap();
        assert_eq!(q(DOC, r), "inline code` and a [link");
    }

    #[test]
    fn across_blocks() {
        let r = locate(DOC, "First point\nSecond", None).unwrap();
        assert_eq!(q(DOC, r), "First point\n- Second");
        let r = locate(DOC, "example.com).\n\nFirst", None);
        assert!(r.is_none(), "link URL is not visible text");
        let r = locate(DOC, "link.\nFirst point", None).unwrap();
        assert_eq!(q(DOC, r), "link](https://example.com).\n\n- First point");
    }

    /// A tight list (no blank lines) nests without a paragraph between an
    /// item's text and its sublist; the selection (as Rune reported it)
    /// has a line break there.
    #[test]
    fn tight_nested_lists() {
        let src = "Suggested reading order:\n\n1. `control_server.py` (the largest change)\n   - **One owner**: a single manager thread.\n   - Timeout: see `--cleanup-timeout`.\n2. Next file\n";
        let sel =
            "1. control_server.py (the largest change)\n   - One owner: a single manager thread.";
        let r = locate(src, sel, None).unwrap();
        assert_eq!(
            q(src, r),
            "control_server.py` (the largest change)\n   - **One owner**: a single manager thread."
        );
        let sel = "   - Timeout: see --cleanup-timeout.\n2. Next file";
        let r = locate(src, sel, None).unwrap();
        assert_eq!(q(src, r), "Timeout: see `--cleanup-timeout`.\n2. Next file");
        let r = locate("- Outer\n  - Inner\n", "- Outer\n  - Inner", None).unwrap();
        assert_eq!(q("- Outer\n  - Inner\n", r), "Outer\n  - Inner");
    }

    /// Rune's selection text for whole list items carries their Markdown
    /// markers (strings as Rune reported them).
    #[test]
    fn list_markers_in_the_selection() {
        let r = locate(DOC, "- First point", None).unwrap();
        assert_eq!(q(DOC, r), "First point");
        let r = locate(DOC, "First point\n- Second po", None).unwrap();
        assert_eq!(q(DOC, r), "First point\n- Second po");
        let src = "Intro.\n\n1. First numbered\n2. Second numbered\n\n- Outer item\n  - Inner item\n\n- [ ] Task open\n- [x] Task done\n\n> Quoted line\n> and more\n";
        for (sel, want) in [
            (
                "1. First numbered\n2. Second numbered",
                "First numbered\n2. Second numbered",
            ),
            ("- Outer item\n  - Inner item", "Outer item\n  - Inner item"),
            (
                "- [ ] Task open\n- [x] Task done",
                "Task open\n- [x] Task done",
            ),
            ("> Quoted line\n> and more", "Quoted line\n> and more"),
        ] {
            let r = locate(src, sel, None).unwrap_or_else(|| panic!("{sel:?}"));
            assert_eq!(q(src, r), want, "{sel:?}");
        }
        // Text that really has a marker matches as it is.
        let code = "```\n- not a list\n```\n\n- a list";
        let r = locate(code, "- not a list", None).unwrap();
        assert_eq!(q(code, r), "- not a list");
        assert!(locate(DOC, "- Nowhere", None).is_none());
    }

    #[test]
    fn code_and_tables() {
        let r = locate(DOC, "fn main()", None).unwrap();
        assert_eq!(q(DOC, r), "fn main()");
        let r = locate(DOC, "a new session", None).unwrap();
        assert_eq!(q(DOC, r), "a new session");
    }

    #[test]
    fn hint_picks_the_nearest_occurrence() {
        let src = "alpha beta\n\nalpha gamma\n\nalpha delta";
        let blocks = top_level_blocks(src);
        assert_eq!(blocks.len(), 3);
        let r = locate(src, "alpha", Some(blocks[1].start)).unwrap();
        assert_eq!(r.start, src.find("alpha gamma").unwrap());
        let r = locate(src, "alpha", None).unwrap();
        assert_eq!(r.start, 0);
    }

    #[test]
    fn utf8_and_whitespace() {
        let src = "Über   schön\nnext *line*";
        let r = locate(src, "schön next line", None).unwrap();
        assert_eq!(q(src, r), "schön\nnext *line");
        assert!(locate(src, "   ", None).is_none());
        assert!(locate(src, "absent", None).is_none());
    }

    #[test]
    fn point_inside_an_element() {
        // "This reply exercises the renderer: bold, italic, …" as Rune draws it.
        let el = "This reply exercises the renderer: bold, italic, \u{202f}\u{202f}\u{2066}inline code\u{2069}\u{202f}\u{202f} and a link.";
        let at = |needle: &str| {
            let off = el.find(needle).unwrap();
            let src_off = locate_point(DOC, el, off, None).unwrap();
            DOC[src_off..].chars().next().unwrap()
        };
        assert_eq!(at("exercises"), 'e');
        assert_eq!(at("italic"), 'i');
        assert!(
            DOC[locate_point(DOC, el, el.find("italic").unwrap(), None).unwrap()..]
                .starts_with("italic")
        );
        assert!(
            DOC[locate_point(DOC, el, el.find("inline").unwrap(), None).unwrap()..]
                .starts_with("inline code`")
        );
        assert!(
            DOC[locate_point(DOC, el, el.find("link.").unwrap(), None).unwrap()..]
                .starts_with("link]")
        );
        // Past the end clamps to the last character.
        assert!(locate_point(DOC, el, el.len() + 5, None).is_some());
        // List items and table cells are their own elements.
        let off = locate_point(DOC, "Second point", 7, None).unwrap();
        assert!(DOC[off..].starts_with("point"));
        let off = locate_point(DOC, "a new session", 2, None).unwrap();
        assert!(DOC[off..].starts_with("new session"));
    }

    #[test]
    fn path_block_index() {
        assert_eq!(
            block_index_from_path("root/col/md-abc/b3/i0/b0", "md-abc"),
            Some(3)
        );
        assert_eq!(block_index_from_path("root/md-abc/x", "md-abc"), None);
    }
}
