//! Markdown to HTML for the web client (connections that sent
//! `Hello { html: true }`).
//!
//! The phone client shows messages as HTML, and a selection in it must map
//! back to byte offsets in `Message::markdown` exactly (anchors are source
//! offsets, SPEC §4). So every piece of text says where it came from:
//!
//! * `<span data-s="S">text</span>`: `text` is `markdown[S..S + len]` byte for
//!   byte, so a position inside it maps to `S` plus the UTF-8 length of the
//!   text before it.
//! * `<span data-s="S" data-e="E">text</span>`: atomic. The text differs from
//!   its source (an entity, a CRLF line break, a hard break, a code span
//!   across lines...) and stands for `markdown[S..E]` as a whole.
//!
//! Spans never nest, follow each other in source order without overlapping,
//! and hold every text node of the output.
//!
//! The output is safe for `innerHTML`: text and attributes are escaped, raw
//! HTML shows as text, links only get an `href` for http(s) and mailto, and
//! images become links labelled with their alt text (nothing loads). An
//! image file on this machine becomes `<a class="image" data-src="…">`,
//! which the client swaps for the picture (`GetLinkedImage`).
//!
//! It uses the parser and options of `burrow_client::locate` and Rune's
//! Markdown, so every client sees the same structure.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write;
use std::ops::Range;

use burrow_protocol::file_link::{
    MAX_REFERENCED_IMAGES, image_paths_in_code, image_paths_in_text, is_local_image,
    is_local_image_ref, local_image_key,
};
use burrow_protocol::{DeltaKind, MessageKind, ServerEvent};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd};

/// Adds `Message::html` to the text messages (prompts and replies) an event
/// carries: the only ones a passage can be selected in. Notices are shown
/// as one plain line, so their HTML would only cost bytes on a phone link.
/// A borrowed event (bus events are shared by every connection) is copied
/// only when it has a text message.
pub fn annotate(ev: &mut Cow<'_, ServerEvent>) {
    let has_text = match &**ev {
        ServerEvent::Transcript { messages, .. }
        | ServerEvent::MessagesAppended { messages, .. }
        | ServerEvent::TranscriptTail { messages, .. }
        | ServerEvent::Trace { messages, .. } => {
            messages.iter().any(|m| m.kind == MessageKind::Text)
        }
        _ => false,
    };
    if !has_text {
        return;
    }
    if let ServerEvent::Transcript { messages, .. }
    | ServerEvent::MessagesAppended { messages, .. }
    | ServerEvent::TranscriptTail { messages, .. }
    | ServerEvent::Trace { messages, .. } = ev.to_mut()
    {
        for m in messages {
            if m.kind == MessageKind::Text {
                m.html = Some(render(&m.markdown));
            }
        }
    }
}

/// Renders Markdown to offset-annotated HTML (see the module docs).
pub fn render(markdown: &str) -> String {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut w = Writer::new(markdown);
    for (ev, range) in Parser::new_ext(markdown, options).into_offset_iter() {
        w.event(ev, range);
    }
    w.close();
    w.emit_referenced_images();
    w.out
}

/// One connection's streaming text blocks, so the finished paragraphs of a
/// reply show as Markdown while the rest still streams in
/// ([`ServerEvent::LiveHtml`]). It sees exactly the events the connection
/// is sent, so its text is the client's.
#[derive(Default)]
pub struct Live {
    /// (thread, live id) → the block's text so far and its rendered prefix.
    blocks: HashMap<(String, String), (String, usize)>,
}

impl Live {
    /// The `LiveHtml` events to send after `ev`.
    pub fn after(&mut self, ev: &ServerEvent) -> Vec<ServerEvent> {
        match ev {
            ServerEvent::Delta {
                thread,
                live_id,
                kind: DeltaKind::Text,
                text,
            } => {
                let key = (thread.clone(), live_id.clone());
                let b = self.blocks.entry(key).or_default();
                b.0.push_str(text);
                self.grown(thread, live_id).into_iter().collect()
            }
            ServerEvent::Streaming { thread, blocks } => {
                self.blocks.retain(|(t, _), _| t != thread);
                let mut out = Vec::new();
                for b in blocks.iter().filter(|b| b.kind == DeltaKind::Text) {
                    let key = (thread.clone(), b.live_id.clone());
                    self.blocks.insert(key, (b.text.clone(), 0));
                    out.extend(self.grown(thread, &b.live_id));
                }
                out
            }
            ServerEvent::MessageComplete { thread, live_id } => {
                self.blocks.remove(&(thread.clone(), live_id.clone()));
                Vec::new()
            }
            ServerEvent::TurnComplete { thread, .. } => {
                self.blocks.retain(|(t, _), _| t != thread);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// A `LiveHtml` when the block's finished part grew.
    fn grown(&mut self, thread: &str, live_id: &str) -> Option<ServerEvent> {
        let (text, shown) = self
            .blocks
            .get_mut(&(thread.to_owned(), live_id.to_owned()))?;
        let end = finished(text);
        if end <= *shown {
            return None;
        }
        *shown = end;
        let done = &text[..end];
        Some(ServerEvent::LiveHtml {
            thread: thread.to_owned(),
            live_id: live_id.to_owned(),
            len: done.encode_utf16().count(),
            html: render(done),
        })
    }
}

/// The byte length of `text`'s finished paragraphs: up to its last blank
/// line or closed code fence that is outside a code fence. What comes after
/// may still change how it parses (a table, a list, a fence).
fn finished(text: &str) -> usize {
    let mut end = 0;
    let mut fence: Option<(u8, usize)> = None; // the open fence: its char and length
    let mut pos = 0;
    // Only whole lines: the last one may still be growing.
    while let Some(nl) = text[pos..].find('\n') {
        let line = &text[pos..pos + nl];
        let next = pos + nl + 1;
        let t = line.trim_start_matches(' ');
        let marker = (line.len() - t.len() < 4)
            .then(|| {
                let c = *t.as_bytes().first()?;
                let n = t.bytes().take_while(|&b| b == c).count();
                ((c == b'`' || c == b'~') && n >= 3).then_some((c, n))
            })
            .flatten();
        match (fence, marker) {
            (None, Some(m)) => fence = Some(m),
            (Some((c, n)), Some((mc, mn))) if mc == c && mn >= n && t[mn..].trim().is_empty() => {
                fence = None;
                end = next;
            }
            (None, None) if line.trim().is_empty() => end = next,
            _ => {}
        }
        pos = next;
    }
    end
}

struct Writer<'a> {
    src: &'a str,
    out: String,
    /// Source end of the verbatim span left open at the end of `out`: text
    /// that continues the source right there joins it.
    open: Option<usize>,
    /// For each link and image being written: whether it became an `<a>`.
    links: Vec<bool>,
    /// For each image being written: the length of `out` after its start,
    /// its source range and its URL, shown when it has no alt text.
    images: Vec<(usize, Range<usize>, String)>,
    /// The current table's column alignments, column, and whether in its head.
    aligns: Vec<Alignment>,
    col: usize,
    head: bool,
    /// Nesting counters for collecting referenced local image paths outside
    /// code blocks, links, and inline images.
    code_block: usize,
    in_link: usize,
    in_image: usize,
    inline_image_keys: Vec<String>,
    ref_images: Vec<(String, String)>,
}

impl<'a> Writer<'a> {
    fn new(src: &'a str) -> Self {
        Writer {
            src,
            out: String::with_capacity(src.len() * 2),
            open: None,
            links: Vec::new(),
            images: Vec::new(),
            aligns: Vec::new(),
            col: 0,
            head: false,
            code_block: 0,
            in_link: 0,
            in_image: 0,
            inline_image_keys: Vec::new(),
            ref_images: Vec::new(),
        }
    }

    fn push_ref_image(&mut self, candidate: &str) {
        if self.ref_images.len() >= MAX_REFERENCED_IMAGES || !is_local_image_ref(candidate) {
            return;
        }
        let Some(key) = local_image_key(candidate) else {
            return;
        };
        if !self.ref_images.iter().any(|(k, _)| k == &key) {
            self.ref_images.push((key, candidate.to_string()));
        }
    }

    fn emit_referenced_images(&mut self) {
        for (key, src) in &self.ref_images {
            if self.inline_image_keys.contains(key) {
                continue;
            }
            self.out.push_str("<a class=\"ref-img\" data-src=\"");
            escape(&mut self.out, src, true);
            self.out.push_str("\"></a>");
        }
    }

    fn event(&mut self, ev: Event, range: Range<usize>) {
        match ev {
            Event::Start(tag) => self.start(tag, range),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => {
                if self.code_block == 0 && self.in_image == 0 && self.in_link == 0 {
                    for p in image_paths_in_text(&t) {
                        self.push_ref_image(&p);
                    }
                }
                self.text(range, &t);
            }
            // Raw HTML too: shown as the text it is.
            Event::Html(t) | Event::InlineHtml(t) => self.text(range, &t),
            Event::Code(t) => {
                if self.code_block == 0 && self.in_image == 0 && self.in_link == 0 {
                    for p in image_paths_in_code(&t) {
                        self.push_ref_image(&p);
                    }
                }
                self.tag("<code>");
                self.code_span(range, &t);
                self.tag("</code>");
            }
            Event::SoftBreak => self.text(range, "\n"),
            Event::HardBreak => {
                self.close();
                let _ = write!(
                    self.out,
                    "<span data-s=\"{}\" data-e=\"{}\"><br></span>",
                    range.start, range.end
                );
            }
            Event::Rule => self.tag("<hr>"),
            Event::TaskListMarker(true) => self.tag("<input type=\"checkbox\" disabled checked>"),
            Event::TaskListMarker(false) => self.tag("<input type=\"checkbox\" disabled>"),
            // Footnotes and math are not enabled.
            Event::FootnoteReference(_) | Event::InlineMath(_) | Event::DisplayMath(_) => {}
        }
    }

    fn start(&mut self, tag: Tag, range: Range<usize>) {
        match tag {
            Tag::Paragraph => self.tag("<p>"),
            Tag::Heading { level, .. } => {
                self.close();
                let _ = write!(self.out, "<h{}>", level as u8);
            }
            Tag::BlockQuote(_) => self.tag("<blockquote>"),
            Tag::CodeBlock(CodeBlockKind::Fenced(info)) => {
                self.code_block += 1;
                self.tag("<pre><code");
                if let Some(lang) = info.split_whitespace().next() {
                    self.out.push_str(" class=\"language-");
                    escape(&mut self.out, lang, true);
                    self.out.push('"');
                }
                self.out.push('>');
            }
            Tag::CodeBlock(CodeBlockKind::Indented) => {
                self.code_block += 1;
                self.tag("<pre><code>");
            }
            Tag::HtmlBlock => {
                self.code_block += 1;
                self.tag("<pre class=\"raw-html\"><code>");
            }
            Tag::List(Some(1)) => self.tag("<ol>"),
            Tag::List(Some(n)) => {
                self.close();
                let _ = write!(self.out, "<ol start=\"{n}\">");
            }
            Tag::List(None) => self.tag("<ul>"),
            Tag::Item => self.tag("<li>"),
            Tag::Table(aligns) => {
                self.aligns = aligns;
                self.tag("<table>");
            }
            Tag::TableHead => {
                (self.head, self.col) = (true, 0);
                self.tag("<thead><tr>");
            }
            Tag::TableRow => {
                self.col = 0;
                self.tag("<tr>");
            }
            Tag::TableCell => {
                self.tag(if self.head { "<th" } else { "<td" });
                self.out.push_str(match self.aligns.get(self.col) {
                    Some(Alignment::Left) => " style=\"text-align:left\">",
                    Some(Alignment::Center) => " style=\"text-align:center\">",
                    Some(Alignment::Right) => " style=\"text-align:right\">",
                    _ => ">",
                });
            }
            Tag::Emphasis => self.tag("<em>"),
            Tag::Strong => self.tag("<strong>"),
            Tag::Strikethrough => self.tag("<del>"),
            Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            } => {
                if self.code_block == 0 && self.in_image == 0 {
                    self.push_ref_image(&dest_url);
                }
                self.in_link += 1;
                self.link("", link_type, &dest_url, &title);
            }
            Tag::Image {
                link_type,
                dest_url,
                title,
                ..
            } => {
                self.in_image += 1;
                if is_local_image(&dest_url)
                    && let Some(key) = local_image_key(&dest_url)
                    && !self.inline_image_keys.contains(&key)
                {
                    self.inline_image_keys.push(key);
                }
                if !self.links.contains(&true) && is_local_image(&dest_url) {
                    self.links.push(true);
                    self.tag("<a class=\"image\" data-src=\"");
                    escape(&mut self.out, &dest_url, true);
                    self.out.push_str("\">");
                } else {
                    self.link(" class=\"image\"", link_type, &dest_url, &title);
                }
                self.images
                    .push((self.out.len(), range, dest_url.into_string()));
            }
            // Not enabled: footnotes, definition lists, metadata, super- and
            // subscript.
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.tag("</p>"),
            TagEnd::Heading(level) => {
                self.close();
                let _ = write!(self.out, "</h{}>", level as u8);
            }
            TagEnd::BlockQuote(_) => self.tag("</blockquote>"),
            TagEnd::CodeBlock | TagEnd::HtmlBlock => {
                self.code_block = self.code_block.saturating_sub(1);
                self.tag("</code></pre>");
            }
            TagEnd::List(true) => self.tag("</ol>"),
            TagEnd::List(false) => self.tag("</ul>"),
            TagEnd::Item => self.tag("</li>"),
            TagEnd::Table => self.tag("</tbody></table>"),
            TagEnd::TableHead => {
                self.head = false;
                self.tag("</tr></thead><tbody>");
            }
            TagEnd::TableRow => self.tag("</tr>"),
            TagEnd::TableCell => {
                self.col += 1;
                self.tag(if self.head { "</th>" } else { "</td>" });
            }
            TagEnd::Emphasis => self.tag("</em>"),
            TagEnd::Strong => self.tag("</strong>"),
            TagEnd::Strikethrough => self.tag("</del>"),
            TagEnd::Link => {
                self.in_link = self.in_link.saturating_sub(1);
                self.end_link();
            }
            TagEnd::Image => {
                self.in_image = self.in_image.saturating_sub(1);
                if let Some((mark, range, url)) = self.images.pop()
                    && self.out.len() == mark
                {
                    // No alt text: label it with its URL so it stays visible.
                    let label = if url.is_empty() { "image" } else { &url };
                    self.atomic(range, label);
                }
                self.end_link();
            }
            _ => {}
        }
    }

    /// Opens a link or an image: an `<a>` when its URL is safe to follow and
    /// no `<a>` is open (they can't nest), else nothing, so its text shows
    /// as plain text.
    fn link(&mut self, class: &str, kind: LinkType, url: &str, title: &str) {
        let href = if self.links.contains(&true) {
            None
        } else {
            href(kind, url)
        };
        self.links.push(href.is_some());
        let Some(href) = href else { return };
        self.tag("<a");
        self.out.push_str(class);
        self.out.push_str(" href=\"");
        escape(&mut self.out, &href, true);
        if !title.is_empty() {
            self.out.push_str("\" title=\"");
            escape(&mut self.out, title, true);
        }
        self.out
            .push_str("\" rel=\"noopener noreferrer\" target=\"_blank\">");
    }

    fn end_link(&mut self) {
        if self.links.pop() == Some(true) {
            self.tag("</a>");
        }
    }

    /// Text rendered from `src[range]`: verbatim when it is that source, else
    /// atomic.
    fn text(&mut self, range: Range<usize>, t: &str) {
        if t.is_empty() {
            return;
        }
        if range.len() == t.len() && self.is_source(range.start, t) {
            self.verbatim(range.start, t);
        } else {
            self.atomic(range, t);
        }
    }

    /// A code span's text is its source between the backtick fences, less a
    /// space on each side when both sides have one (CommonMark). A line
    /// break inside becomes a space, which makes it atomic.
    fn code_span(&mut self, range: Range<usize>, t: &str) {
        let fence = self.src[range.clone()]
            .bytes()
            .take_while(|&b| b == b'`')
            .count();
        let start = range.start + fence;
        match [start, start + 1]
            .into_iter()
            .find(|&s| self.is_source(s, t))
        {
            Some(s) => self.verbatim(s, t),
            None => self.atomic(start..(range.end - fence).max(start), t),
        }
    }

    /// `t` is the source at `at`, and survives the HTML parser as it is (it
    /// drops NUL characters).
    fn is_source(&self, at: usize, t: &str) -> bool {
        self.src.get(at..at + t.len()) == Some(t) && !t.contains('\0')
    }

    fn verbatim(&mut self, start: usize, t: &str) {
        if self.open != Some(start) {
            self.close();
            let _ = write!(self.out, "<span data-s=\"{start}\">");
        }
        escape(&mut self.out, t, false);
        self.open = Some(start + t.len());
    }

    fn atomic(&mut self, range: Range<usize>, t: &str) {
        self.close();
        let _ = write!(
            self.out,
            "<span data-s=\"{}\" data-e=\"{}\">",
            range.start, range.end
        );
        escape(&mut self.out, t, false);
        self.out.push_str("</span>");
    }

    /// Writes markup, ending the open text span first.
    fn tag(&mut self, html: &str) {
        self.close();
        self.out.push_str(html);
    }

    fn close(&mut self) {
        if self.open.take().is_some() {
            self.out.push_str("</span>");
        }
    }
}

/// The `href` for a link, or `None` when following it could run code or
/// open something local: only http(s) and mailto are kept.
fn href(kind: LinkType, url: &str) -> Option<String> {
    if kind == LinkType::Email {
        return Some(format!("mailto:{url}"));
    }
    let safe = ["http:", "https:", "mailto:"].iter().any(|p| {
        url.get(..p.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(p))
    });
    safe.then(|| url.to_string())
}

/// Escapes text, or a double-quoted attribute value when `attr`. A CR is
/// written as a reference because the HTML parser turns a literal one into a
/// line feed, and a NUL (which it drops) as U+FFFD.
fn escape(out: &mut String, s: &str, attr: bool) {
    let mut done = 0;
    for (i, b) in s.bytes().enumerate() {
        let rep = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' if attr => "&quot;",
            b'\r' => "&#13;",
            0 => "\u{fffd}",
            _ => continue,
        };
        out.push_str(&s[done..i]);
        out.push_str(rep);
        done = i + 1;
    }
    out.push_str(&s[done..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use burrow_protocol::{Message, Role};

    #[test]
    fn finished_paragraphs_stop_at_blank_lines_outside_fences() {
        assert_eq!(finished("one line still growing"), 0);
        assert_eq!(finished("para\n\nnext"), 6);
        assert_eq!(finished("| a | b |\n|---|---|\n| 1 | 2 |\n"), 0);
        // A blank line inside an open fence doesn't count; the close does.
        let open = "intro\n\n```rust\nfn a() {}\n\nfn b() {}\n";
        assert_eq!(finished(open), 7);
        let closed = format!("{open}```\nafter");
        assert_eq!(finished(&closed), closed.len() - "after".len());
        // A shorter or different fence doesn't close it.
        assert_eq!(finished("````\n```\n\n"), 0);
        assert_eq!(finished("~~~\n```\n~~~\n"), 12);
    }

    #[test]
    fn live_sends_html_when_a_paragraph_finishes() {
        let delta = |text: &str| ServerEvent::Delta {
            thread: "t".into(),
            live_id: "m#0".into(),
            kind: burrow_protocol::DeltaKind::Text,
            text: text.into(),
        };
        let mut live = Live::default();
        assert!(live.after(&delta("**héllo**")).is_empty());
        let out = live.after(&delta(" world\n\nnext"));
        let [ServerEvent::LiveHtml { len, html, .. }] = out.as_slice() else {
            panic!("{out:?}")
        };
        assert_eq!(*len, "**héllo** world\n\n".encode_utf16().count());
        assert!(html.contains("<strong>"), "{html}");
        // Nothing new finished: nothing sent.
        assert!(live.after(&delta(" more")).is_empty());
        // A reconnect's copy replaces the text held.
        let streaming = ServerEvent::Streaming {
            thread: "t".into(),
            blocks: vec![burrow_protocol::StreamingBlock {
                live_id: "m#0".into(),
                kind: burrow_protocol::DeltaKind::Text,
                text: "# Title\n\n".into(),
                done: false,
            }],
        };
        let out = live.after(&streaming);
        assert!(
            matches!(out.as_slice(), [ServerEvent::LiveHtml { len: 9, .. }]),
            "{out:?}"
        );
        live.after(&ServerEvent::MessageComplete {
            thread: "t".into(),
            live_id: "m#0".into(),
        });
        assert!(live.blocks.is_empty());
    }

    const TAGS: &[&str] = &[
        "p",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "blockquote",
        "pre",
        "code",
        "ul",
        "ol",
        "li",
        "table",
        "thead",
        "tbody",
        "tr",
        "th",
        "td",
        "em",
        "strong",
        "del",
        "a",
        "span",
        "br",
        "hr",
        "input",
    ];
    const ATTRS: &[&str] = &[
        "data-s", "data-e", "class", "href", "title", "rel", "target", "start", "style", "type",
        "disabled", "checked", "data-src",
    ];
    const BLOCKS: &[&str] = &[
        "p",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "blockquote",
        "pre",
        "ul",
        "ol",
        "li",
        "table",
        "tr",
        "hr",
    ];

    /// A tag's name (with a leading `/` when closing) and attributes.
    fn parse_tag(tag: &str) -> (&str, Vec<(&str, &str)>) {
        let inner = &tag[1..tag.len() - 1];
        let (name, mut rest) = inner.split_once(' ').unwrap_or((inner, ""));
        let mut attrs = vec![];
        while !rest.is_empty() {
            rest = rest.trim_start();
            let end = rest.find([' ', '=']).unwrap_or(rest.len());
            let key = &rest[..end];
            rest = &rest[end..];
            let value = match rest.strip_prefix("=\"") {
                Some(v) => {
                    let q = v.find('"').expect("unterminated attribute");
                    rest = &v[q + 1..];
                    &v[..q]
                }
                None => "",
            };
            attrs.push((key, value));
        }
        (name, attrs)
    }

    fn unescape(s: &str) -> String {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#13;", "\r")
            .replace("&amp;", "&")
    }

    /// Renders `md`, checks the offset contract and the output's safety, and
    /// returns the text a browser shows (block ends as line breaks, table
    /// cells ended by `|`, checkboxes as `[ ]`/`[x]`).
    fn check(md: &str) -> String {
        let html = render(md);
        let ctx = || format!("{md:?} -> {html}");
        let mut visible = String::new();
        let newline = |v: &mut String| {
            if !v.is_empty() && !v.ends_with('\n') {
                v.push('\n');
            }
        };
        // The open span: (S, E if atomic, its text).
        let mut span: Option<(usize, Option<usize>, String)> = None;
        let mut covered = 0; // source end of the previous span
        let mut anchors = 0;
        let mut rest = html.as_str();
        while !rest.is_empty() {
            if !rest.starts_with('<') {
                let end = rest.find('<').unwrap_or(rest.len());
                let text = unescape(&rest[..end]);
                rest = &rest[end..];
                let (_, _, t) = span
                    .as_mut()
                    .unwrap_or_else(|| panic!("text outside a span: {}", ctx()));
                t.push_str(&text);
                visible.push_str(&text);
                continue;
            }
            let end = rest
                .find('>')
                .unwrap_or_else(|| panic!("open tag: {}", ctx()))
                + 1;
            let (name, attrs) = parse_tag(&rest[..end]);
            rest = &rest[end..];
            let bare = name.trim_start_matches('/');
            assert!(TAGS.contains(&bare), "tag {name}: {}", ctx());
            let attr = |k: &str| attrs.iter().find(|(a, _)| *a == k).map(|(_, v)| *v);
            for (k, v) in &attrs {
                assert!(ATTRS.contains(k), "attribute {k}: {}", ctx());
                if *k == "href" {
                    let v = v.to_ascii_lowercase();
                    assert!(
                        ["http:", "https:", "mailto:"]
                            .iter()
                            .any(|p| v.starts_with(p)),
                        "href {v}: {}",
                        ctx()
                    );
                }
            }
            if BLOCKS.contains(&bare) {
                newline(&mut visible);
            }
            match name {
                "span" => {
                    assert!(span.is_none(), "nested span: {}", ctx());
                    let s: usize = attr("data-s").expect("data-s").parse().unwrap();
                    let e = attr("data-e").map(|e| e.parse::<usize>().unwrap());
                    assert!(s >= covered, "span at {s} before {covered}: {}", ctx());
                    if let Some(e) = e {
                        assert!(s <= e && e <= md.len(), "atomic {s}..{e}: {}", ctx());
                    }
                    span = Some((s, e, String::new()));
                }
                "/span" => {
                    let (s, e, text) = span.take().expect("stray </span>");
                    covered = match e {
                        Some(e) => e,
                        None => {
                            assert!(!text.is_empty(), "empty span: {}", ctx());
                            assert_eq!(md.get(s..s + text.len()), Some(text.as_str()), "{}", ctx());
                            s + text.len()
                        }
                    };
                }
                "br" => {
                    assert!(
                        matches!(span, Some((_, Some(_), _))),
                        "<br> outside an atomic span: {}",
                        ctx()
                    );
                    visible.push('\n');
                }
                "input" => {
                    let done = attrs.iter().any(|(k, _)| *k == "checked");
                    visible.push_str(if done { "[x] " } else { "[ ] " });
                }
                "/td" | "/th" => visible.push('|'),
                "a" => {
                    assert_eq!(anchors, 0, "nested <a>: {}", ctx());
                    anchors += 1;
                }
                "/a" => anchors -= 1,
                _ => {}
            }
        }
        assert!(span.is_none() && anchors == 0, "unclosed: {}", ctx());
        visible.trim_end_matches('\n').to_string()
    }

    #[test]
    fn spans_map_to_the_source() {
        let cases: &[(&str, &str)] = &[
            ("", ""),
            (
                "Hello *world*, **bold** and ~~gone~~.",
                "Hello world, bold and gone.",
            ),
            (
                "Para one\nstill one\n\nPara two",
                "Para one\nstill one\nPara two",
            ),
            ("# Title #\n\nSetext\n---\n###### six", "Title\nSetext\nsix"),
            ("- a\n- b\n  - nested *x*\n- c", "a\nb\nnested x\nc"),
            ("- loose\n\n- items\n", "loose\nitems"),
            (
                "1. one\n2. two\n   1. sub\n\n3) three\n4) four",
                "one\ntwo\nsub\nthree\nfour",
            ),
            (
                "Use `` `code` `` or ``` `` ``` or ` x ` or `a\nb` here",
                "Use `code` or `` or x or a b here",
            ),
            (
                "```rust\nfn main() {\n    println!(\"<hi>\");\n}\n```",
                "fn main() {\n    println!(\"<hi>\");\n}",
            ),
            ("```\n```\n\n~~~\n\n~~~", ""),
            (
                "    indented\n    code\n\n\tand tab",
                "indented\ncode\n\nand tab",
            ),
            (
                "> ```\n> quoted code\n> ```\n> - list in quote",
                "quoted code\nlist in quote",
            ),
            (
                "| a | b \\| c | `d \\| e` |\n|:-|-:|:-:|\n| `x` | **y** | |\n",
                "a|b | c|d | e|\nx|y||",
            ),
            ("> quoted\n> more\n>\n> > deeper", "quoted\nmore\ndeeper"),
            (
                "[site](https://example.com \"T\") [rel](./x.md) <https://auto.link> <me@x.org> [ref]\n\n[ref]: HTTP://R.COM",
                "site rel https://auto.link me@x.org ref",
            ),
            (
                "a &amp; b &lt;c&gt; &#65; &copy; &nbsp;x &bogus;",
                "a & b <c> A © \u{a0}x &bogus;",
            ),
            ("\\*not em\\* \\\\ \\` \\<b>", "*not em* \\ ` <b>"),
            ("line  \nbreak\\\nagain", "line\nbreak\nagain"),
            (
                "one\r\ntwo  \r\nthree\r\n\r\n```\r\ncode\r\nmore\r\n```\r\n",
                "one\ntwo\nthree\ncode\nmore",
            ),
            (
                "Hello 👋 *wörld* `日本` — ok\n\n| é | 😀 |\n|-|-|\n| ü | ✓ |",
                "Hello 👋 wörld 日本 — ok\né|😀|\nü|✓|",
            ),
            (
                "<script>alert(1)</script>\n\ntext <img src=x onerror=alert(1)> end <!-- c -->",
                "<script>alert(1)</script>\ntext <img src=x onerror=alert(1)> end <!-- c -->",
            ),
            ("<div>\r\n<b>x</b>\r\n</div>\r\n", "<div>\n<b>x</b>\n</div>"),
            (
                "[x](javascript:alert(1)) [y](JaVaScRiPt:alert(1)) [z](data:text/html,hi) ![i](javascript:alert(1)) [w]( vbscript:x)",
                "x y z i w",
            ),
            (
                "![alt *text*](https://img/x.png \"t\") ![](https://img/y.png) ![](local.png)",
                "alt text https://img/y.png local.png",
            ),
            (
                "[![a](https://i/p.png)](https://l) ![a [b](https://c) d](https://e)",
                "a a b d",
            ),
            ("- [ ] todo\n- [x] done", "[ ] todo\n[x] done"),
            ("a\0b `c\0`", "a\u{fffd}b c\u{fffd}"),
            ("a\n\n---\n\nb\n***", "a\nb"),
            (
                "```js\" onclick=\"x\ncode\n```\n[t](https://x.com/\"onmouseover=\"y \"ti\\\"tle\")",
                "code\nt",
            ),
            ("foo_bar_baz *em*_x_", "foo_bar_baz emx"),
        ];
        for (md, want) in cases {
            assert_eq!(check(md), *want, "{md:?} -> {}", render(md));
            // Every prefix too: unclosed fences, half links, cut entities...
            for (i, _) in md.char_indices() {
                check(&md[..i]);
            }
        }
    }

    #[test]
    fn exact_output() {
        assert_eq!(
            render("Hello *world* & `x`"),
            "<p><span data-s=\"0\">Hello </span><em><span data-s=\"7\">world</span></em>\
             <span data-s=\"13\"> &amp; </span><code><span data-s=\"17\">x</span></code></p>"
        );
        // An entity and a CRLF soft break are atomic; the escaped `*` drops
        // its backslash, so its span starts after it; text that continues the
        // source joins the previous span.
        assert_eq!(
            render("a &amp; b\r\n\\*c\nd"),
            "<p><span data-s=\"0\">a </span><span data-s=\"2\" data-e=\"7\">&amp;</span>\
             <span data-s=\"7\"> b</span><span data-s=\"9\" data-e=\"11\">\n</span>\
             <span data-s=\"12\">*c\nd</span></p>"
        );
        assert_eq!(
            render("- [x] [go](https://x.y \"T\")\n\n```sh\nls <dir>\n```\n<div>raw</div>"),
            "<ul><li><input type=\"checkbox\" disabled checked><a href=\"https://x.y\" title=\"T\" \
             rel=\"noopener noreferrer\" target=\"_blank\"><span data-s=\"7\">go</span></a></li></ul>\
             <pre><code class=\"language-sh\"><span data-s=\"35\">ls &lt;dir&gt;\n</span></code></pre>\
             <pre class=\"raw-html\"><code><span data-s=\"48\">&lt;div&gt;raw&lt;/div&gt;</span></code></pre>"
        );
    }

    #[test]
    fn local_images_name_their_file() {
        assert_eq!(
            render("![Front \"view\"](/w/a&b.png)"),
            "<p><a class=\"image\" data-src=\"/w/a&amp;b.png\">\
             <span data-s=\"2\">Front \"view\"</span></a></p>"
        );
        // In a link, on the web, or no image: as before.
        for md in [
            "[![a](b.png)](https://l)",
            "![a](https://i/b.png)",
            "![a](b.rs)",
        ] {
            assert!(!render(md).contains("data-src"), "{md}");
        }
    }

    #[test]
    fn referenced_images_emit_markers_without_breaking_offsets() {
        let md = "See [plot](file:///w/plot.png), `out/a.webp` and /tmp/b.jpg.\n\n\
                  Already inline: ![i](/w/i.png) and [dup](file:///w/i.png).\n\n\
                  ```sh\ncp /tmp/skip.png /tmp/skip2.png\n```";
        let html = render(md);
        assert!(
            html.contains("<a class=\"ref-img\" data-src=\"file:///w/plot.png\"></a>"),
            "{html}"
        );
        assert!(
            html.contains("<a class=\"ref-img\" data-src=\"out/a.webp\"></a>"),
            "{html}"
        );
        assert!(
            html.contains("<a class=\"ref-img\" data-src=\"/tmp/b.jpg\"></a>"),
            "{html}"
        );
        assert!(
            !html.contains("<a class=\"ref-img\" data-src=\"file:///w/i.png\"></a>"),
            "already inline: {html}"
        );
        assert!(!html.contains("skip.png\"></a>"), "in code block: {html}");
        // Offset contract holds across the whole document and every prefix.
        check(md);
        for (i, _) in md.char_indices() {
            check(&md[..i]);
        }
    }

    #[test]
    fn annotates_text_only() {
        let msg = |kind: MessageKind, md: &str| Message {
            questions: Vec::new(),
            images: Vec::new(),
            uuid: "u".into(),
            role: Role::Assistant,
            kind,
            markdown: md.into(),
            turn: 0,
            api_id: None,
            block_index: None,
            unanchorable: None,
            timestamp: None,
            is_fork_prompt: false,
            note: None,
            html: None,
        };
        let shared = ServerEvent::Transcript {
            thread: "t".into(),
            messages: vec![
                msg(MessageKind::Text, "*hi*"),
                msg(MessageKind::Thinking, "hmm"),
                msg(
                    MessageKind::ToolUse {
                        tool_use_id: "x".into(),
                        name: "Bash".into(),
                        detail: None,
                        files: Vec::new(),
                        line: None,
                    },
                    "Bash: ls",
                ),
                msg(MessageKind::Notice, "Interrupted"),
            ],
        };
        let mut ev = Cow::Borrowed(&shared);
        annotate(&mut ev);
        let Cow::Owned(ServerEvent::Transcript { messages, .. }) = &ev else {
            panic!("a copy with HTML")
        };
        let html: Vec<Option<&str>> = messages.iter().map(|m| m.html.as_deref()).collect();
        assert_eq!(
            html,
            [
                Some("<p><em><span data-s=\"1\">hi</span></em></p>"),
                None,
                None,
                None,
            ]
        );
        // Nothing to add: not copied.
        let notices = ServerEvent::MessagesAppended {
            thread: "t".into(),
            messages: vec![msg(MessageKind::Notice, "Interrupted")],
        };
        let mut ev = Cow::Borrowed(&notices);
        annotate(&mut ev);
        assert!(matches!(ev, Cow::Borrowed(_)));
    }
}
