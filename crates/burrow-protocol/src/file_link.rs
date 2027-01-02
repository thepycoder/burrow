//! Files named in messages: the paths behind Markdown links and images
//! (`src/a.rs:12`, `file:///tmp/a.png`, `~/notes.md`), for the clients that
//! open them and the daemon that serves the images.

use std::path::{Path, PathBuf};

/// Maximum referenced images extracted per message (guards against huge
/// directory listings firing hundreds of reads).
pub const MAX_REFERENCED_IMAGES: usize = 24;

/// Whether a Markdown image's source is an image file on the agent's
/// machine, of a type Burrow reads. Not web images: loading one tells its
/// server something, which an agent could be tricked into using.
pub fn is_local_image(src: &str) -> bool {
    scheme(src).is_none()
        && !src.starts_with("//")
        && local_part(src).is_some_and(|(p, _)| crate::image_type_of(&p).is_some())
}

/// Fast pre-check before scanning a message for local image references.
pub fn may_have_image(src: &str) -> bool {
    let bytes = src.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'.' {
            continue;
        }
        let rest = &bytes[i + 1..];
        let hit = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif"]
            .iter()
            .any(|ext| {
                rest.len() >= ext.len() && rest[..ext.len()].eq_ignore_ascii_case(ext.as_bytes())
            });
        if hit {
            return true;
        }
    }
    false
}

/// Canonical deduplication key for a local image path (`file:///tmp/a%20b.png`
/// and `/tmp/a b.png` map to the same key).
pub fn local_image_key(src: &str) -> Option<String> {
    local_part(src).map(|(p, _)| p)
}

/// Stricter check for greedily extracted image references (links, inline code,
/// bare paths): rejects bare extensions (`.png`), globs (`*.png`), web host
/// shorthand (`www.…`), and shell/control characters.
pub fn is_local_image_ref(src: &str) -> bool {
    if src.is_empty()
        || src.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("www."))
        || src
            .bytes()
            .any(|b| matches!(b, b'*' | b'?' | b'<' | b'>' | b'|' | b'\n' | b'\r' | 0))
    {
        return false;
    }
    if !is_local_image(src) {
        return false;
    }
    let Some((path, _)) = local_part(src) else {
        return false;
    };
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(&path);
    let Some((stem, _)) = file_name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty() && !stem.bytes().all(|b| b == b'.')
}

/// Extracts bare local image paths from normal prose text (outside code blocks,
/// links, and images). Strips surrounding quotes and prose punctuation while
/// keeping balanced parentheses inside filenames like `shot(1).png`.
pub fn image_paths_in_text(text: &str) -> Vec<String> {
    if !may_have_image(text) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for raw in text.split_whitespace() {
        let cand = trim_prose_token(raw);
        if is_local_image_ref(cand) {
            out.push(cand.to_string());
        }
    }
    out
}

/// Extracts local image paths from an inline code span (`` `...` ``).
/// Handles both single paths with spaces (`` `renders/front view.png` ``) and
/// commands mentioning image paths (`` `python plot.py -o out/chart.png` ``).
pub fn image_paths_in_code(code: &str) -> Vec<String> {
    if code.contains(['\n', '\r']) || !may_have_image(code) {
        return Vec::new();
    }
    let s = strip_outer_delims(code.trim());
    if s.is_empty() {
        return Vec::new();
    }
    if !s.contains(char::is_whitespace) {
        return if is_local_image_ref(s) {
            vec![s.to_string()]
        } else {
            Vec::new()
        };
    }
    // Check if the whole code span is a single path containing spaces
    // (no shell operators, no flags, and no separate path tokens).
    let has_shell_op = s
        .bytes()
        .any(|b| matches!(b, b';' | b'|' | b'&' | b'=' | b'$' | b'`' | b'\t'))
        || s.contains(" -");
    let tokens: Vec<String> = image_paths_in_text(s);
    if !has_shell_op && is_local_image_ref(s) {
        let starts_like_path = s.starts_with('/')
            || s.starts_with("~/")
            || s.starts_with("./")
            || s.starts_with("../")
            || s.get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
            || s.split_whitespace().next().is_some_and(|w| w.contains('/'));
        let later_has_slash = s.split_whitespace().skip(1).any(|w| w.contains('/'));
        if starts_like_path || (tokens.len() <= 1 && !later_has_slash) {
            return vec![s.to_string()];
        }
    }
    tokens
}

fn strip_outer_delims(mut s: &str) -> &str {
    loop {
        let next = if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
            || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
            || (s.starts_with('<') && s.ends_with('>') && s.len() >= 2)
        {
            &s[1..s.len() - 1]
        } else {
            break;
        };
        s = next.trim();
    }
    s
}

fn trim_prose_token(raw: &str) -> &str {
    let mut s = raw.trim_start_matches(['"', '\'', '`', '<', '(', '[', '{']);
    loop {
        let before = s;
        s = s.trim_end_matches(['"', '\'', '`', '.', ',', ';', ':', '!', '?']);
        for (open, close) in [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')] {
            while s.ends_with(close) {
                let opens = s.bytes().filter(|&b| b == open as u8).count();
                let closes = s.bytes().filter(|&b| b == close as u8).count();
                if closes > opens {
                    s = &s[..s.len() - 1];
                } else {
                    break;
                }
            }
        }
        if s == before {
            break;
        }
    }
    s
}

/// The link's scheme, if it has one other than `file`. A single letter is a
/// Windows drive (`C:\…`), not a scheme.
pub fn scheme(url: &str) -> Option<&str> {
    let (s, _) = url.split_once(':')?;
    let ok = s.len() > 1
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    (ok && !s.eq_ignore_ascii_case("file")).then_some(s)
}

/// The existing file a link points at, and the line it names: a `file:`
/// URL, an absolute path, `~/…`, or a path relative to one of `bases` (the
/// first that has it). A `#L12` fragment or `:12` / `:12:3` / `:12-20`
/// suffix is the line when the path with it doesn't exist.
pub fn resolve(
    url: &str,
    bases: &[PathBuf],
    home: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<(PathBuf, Option<u32>)> {
    let (path, line) = local_part(url)?;
    let mut candidates = vec![(path.clone(), line)];
    if let Some((stripped, at)) = strip_line_suffix(&path) {
        candidates.push((stripped.to_string(), line.or(at)));
    }
    let roots: Vec<Option<&Path>> = if bases.is_empty() {
        vec![None]
    } else {
        bases.iter().map(|b| Some(b.as_path())).collect()
    };
    candidates.into_iter().find_map(|(c, line)| {
        roots.iter().find_map(|base| {
            let p = absolute(&c, *base, home)?;
            exists(&p).then_some((p, line))
        })
    })
}

/// The path in a link (decoded) and the line its `#L12` fragment names.
pub fn local_part(url: &str) -> Option<(String, Option<u32>)> {
    let raw = match url.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("file://") => {
            let rest = &url[7..];
            // file://host/path: only this machine's files.
            match rest.find('/') {
                Some(0) => rest,
                Some(i) if rest[..i].eq_ignore_ascii_case("localhost") => &rest[i..],
                _ => return None,
            }
        }
        _ => url,
    };
    let (path, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    let line = fragment.strip_prefix('L').and_then(|l| {
        let digits = l.find(|c: char| !c.is_ascii_digit()).unwrap_or(l.len());
        l[..digits].parse().ok()
    });
    Some((percent_decode(path), line))
}

/// `path` as an absolute one: `~/…` in `home`, a relative one in `cwd`.
pub fn absolute(path: &str, cwd: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return Some(home?.join(rest));
    }
    let p = Path::new(path);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        Some(cwd?.join(p))
    }
}

/// `foo.rs:12`, `foo.rs:12:3`, `foo.rs:12-20` → `foo.rs` and 12.
pub fn strip_line_suffix(path: &str) -> Option<(&str, Option<u32>)> {
    let mut end = path.len();
    let mut line = None;
    while let Some(i) = path[..end].rfind(':') {
        let tail = &path[i + 1..end];
        let num = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let first = match tail.split_once('-') {
            Some((a, b)) if num(a) && num(b) => a,
            None if num(tail) => tail,
            _ => break,
        };
        if i == 0 {
            break;
        }
        end = i;
        line = Some(first.parse().ok());
    }
    line.map(|l| (&path[..end], l))
}

/// `%20` → ` `; anything malformed stays as written.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(url: &str, files: &[&str]) -> Option<String> {
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        resolve(
            url,
            &[PathBuf::from("/proj/wt"), PathBuf::from("/proj")],
            Some(Path::new("/home/me")),
            &|p| files.iter().any(|f| f == p),
        )
        .map(|(p, line)| match line {
            Some(n) => format!("{} at {n}", p.display()),
            None => p.display().to_string(),
        })
    }

    #[test]
    fn the_agents_folder_comes_before_the_sessions() {
        let both = &["/proj/a.rs", "/proj/wt/a.rs"];
        assert_eq!(res("a.rs", both).as_deref(), Some("/proj/wt/a.rs"));
    }

    #[test]
    fn relative_paths_resolve_against_the_session_folder() {
        assert_eq!(
            res("src/a.rs", &["/proj/src/a.rs"]).as_deref(),
            Some("/proj/src/a.rs")
        );
        assert_eq!(
            res("./a.md", &["/proj/a.md"]).as_deref(),
            Some("/proj/./a.md")
        );
    }

    #[test]
    fn line_fragments_and_suffixes() {
        let f = &["/proj/src/a.rs"];
        for url in [
            "src/a.rs#L12",
            "src/a.rs#L12-L20",
            "src/a.rs:12",
            "src/a.rs:12:3",
            "src/a.rs:12-20",
        ] {
            let want = Some("/proj/src/a.rs at 12");
            assert_eq!(res(url, f).as_deref(), want, "{url}");
        }
        assert_eq!(
            res("src/a.rs#section", f).as_deref(),
            Some("/proj/src/a.rs")
        );
    }

    #[test]
    fn a_colon_that_is_part_of_the_name_stays() {
        assert_eq!(
            res("notes:12", &["/proj/notes:12"]).as_deref(),
            Some("/proj/notes:12")
        );
    }

    #[test]
    fn absolute_home_and_file_urls() {
        assert_eq!(
            res("/etc/x.conf", &["/etc/x.conf"]).as_deref(),
            Some("/etc/x.conf")
        );
        assert_eq!(
            res("~/n.txt", &["/home/me/n.txt"]).as_deref(),
            Some("/home/me/n.txt")
        );
        assert_eq!(
            res("file:///tmp/a%20b.pdf", &["/tmp/a b.pdf"]).as_deref(),
            Some("/tmp/a b.pdf")
        );
        assert_eq!(
            res("file://localhost/tmp/x", &["/tmp/x"]).as_deref(),
            Some("/tmp/x")
        );
        assert_eq!(res("file://other/tmp/x", &["/tmp/x"]), None);
    }

    #[test]
    fn missing_files_resolve_to_nothing() {
        assert_eq!(res("src/gone.rs:3", &[]), None);
    }

    #[test]
    fn a_bare_file_name_with_a_line() {
        assert_eq!(
            res("a.rs:12", &["/proj/a.rs"]).as_deref(),
            Some("/proj/a.rs at 12")
        );
    }

    #[test]
    fn schemes() {
        assert_eq!(scheme("vscode://x"), Some("vscode"));
        assert_eq!(scheme("file:///x"), None);
        assert_eq!(scheme("C:\\x"), None);
        assert_eq!(scheme("src/a.rs:12"), None);
        assert_eq!(scheme("a.rs:12"), Some("a.rs"));
    }

    #[test]
    fn local_images() {
        for src in [
            "/tmp/a.png",
            "out/b.JPG",
            "~/c.webp",
            "file:///tmp/a%20b.gif",
        ] {
            assert!(is_local_image(src), "{src}");
        }
        for src in [
            "https://x.org/a.png",
            "//x.org/a.png",
            "data:image/png;base64,AA",
            "javascript:a.png",
            "file://other/a.png",
            "/etc/passwd",
            "",
        ] {
            assert!(!is_local_image(src), "{src}");
        }
    }

    #[test]
    fn local_image_refs_and_paths() {
        for bad in [
            ".png",
            "..png",
            "/tmp/.png",
            "*.png",
            "out/*.jpg",
            "www.example.com/a.png",
            "https://example.com/a.png",
            "a.rs",
        ] {
            assert!(!is_local_image_ref(bad), "{bad}");
        }
        assert_eq!(
            image_paths_in_text("Saved to /tmp/chart.png. Also see (out/top(1).webp), ~/a.JPG!"),
            ["/tmp/chart.png", "out/top(1).webp", "~/a.JPG"]
        );
        assert_eq!(
            image_paths_in_text("Use .png or *.png or https://x.org/a.png"),
            Vec::<String>::new()
        );
        assert_eq!(image_paths_in_code("out/plot.png"), ["out/plot.png"]);
        assert_eq!(
            image_paths_in_code("/home/me/My Pics/shot 1.png"),
            ["/home/me/My Pics/shot 1.png"]
        );
        assert_eq!(
            image_paths_in_code("renders/front view.png"),
            ["renders/front view.png"]
        );
        assert_eq!(
            image_paths_in_code("front view.png"),
            ["front view.png"]
        );
        assert_eq!(
            image_paths_in_code("open /tmp/shot.png"),
            ["/tmp/shot.png"]
        );
        assert_eq!(
            image_paths_in_code("python plot.py -o out/chart.png"),
            ["out/chart.png"]
        );
        assert_eq!(
            image_paths_in_code("cp a.png b.png"),
            ["a.png", "b.png"]
        );
        assert_eq!(image_paths_in_code("*.png"), Vec::<String>::new());
        assert_eq!(
            local_image_key("file:///tmp/a%20b.png").as_deref(),
            Some("/tmp/a b.png")
        );
    }
}
