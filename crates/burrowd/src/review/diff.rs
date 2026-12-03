//! Unified diff → [`DiffFile`]s (REVIEW-SPEC §8.2).

use burrow_protocol::review::{DiffFile, DiffLine, FileStatus, Hunk, LineKind};

/// Files whose diff has more lines than this show as a stub.
pub const MAX_DIFF_LINES: usize = 20_000;

const ZERO: &str = "0000000000000000000000000000000000000000";

/// Parses `git diff --full-index --find-renames --no-color` output.
pub fn parse(text: &str) -> Vec<DiffFile> {
    let mut files = Vec::new();
    let mut cur: Option<DiffFile> = None;
    let mut hunk: Option<Hunk> = None;
    let (mut old_no, mut new_no) = (0u32, 0u32);
    let finish_hunk = |cur: &mut Option<DiffFile>, hunk: &mut Option<Hunk>| {
        if let (Some(f), Some(h)) = (cur.as_mut(), hunk.take()) {
            f.hunks.push(h);
        }
    };
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            finish_hunk(&mut cur, &mut hunk);
            if let Some(f) = cur.take() {
                files.push(finalize(f));
            }
            let (a, b) = split_git_paths(rest);
            cur = Some(DiffFile {
                path: b.clone(),
                old_path: (a != b).then_some(a),
                status: FileStatus::Modified,
                additions: 0,
                deletions: 0,
                binary: false,
                too_large: false,
                blob_sha: String::new(),
                hunks: Vec::new(),
            });
            continue;
        }
        let Some(f) = cur.as_mut() else { continue };
        if let Some(h) = hunk.as_mut() {
            let kind = match line.as_bytes().first() {
                Some(b' ') => Some(LineKind::Context),
                Some(b'+') => Some(LineKind::Add),
                Some(b'-') => Some(LineKind::Del),
                Some(b'\\') => continue, // "\ No newline at end of file"
                _ => None,
            };
            if let Some(kind) = kind {
                let (old, new) = match kind {
                    LineKind::Context => {
                        old_no += 1;
                        new_no += 1;
                        (Some(old_no - 1), Some(new_no - 1))
                    }
                    LineKind::Add => {
                        new_no += 1;
                        f.additions += 1;
                        (None, Some(new_no - 1))
                    }
                    LineKind::Del => {
                        old_no += 1;
                        f.deletions += 1;
                        (Some(old_no - 1), None)
                    }
                };
                h.lines.push(DiffLine {
                    kind,
                    old,
                    new,
                    text: line[1..].trim_end_matches('\r').to_string(),
                });
                continue;
            }
            // The hunk is over.
            let h = hunk.take().unwrap();
            f.hunks.push(h);
            if line.is_empty() {
                continue;
            }
        }
        parse_header(f, line, &mut hunk, &mut old_no, &mut new_no);
    }
    finish_hunk(&mut cur, &mut hunk);
    if let Some(f) = cur.take() {
        files.push(finalize(f));
    }
    files
}

fn parse_header(
    f: &mut DiffFile,
    line: &str,
    hunk: &mut Option<Hunk>,
    old_no: &mut u32,
    new_no: &mut u32,
) {
    if line.starts_with("new file mode") {
        f.status = FileStatus::Added;
    } else if line.starts_with("deleted file mode") {
        f.status = FileStatus::Deleted;
    } else if let Some(p) = line.strip_prefix("rename from ") {
        f.status = FileStatus::Renamed;
        f.old_path = Some(unquote(p));
    } else if let Some(p) = line.strip_prefix("rename to ") {
        f.path = unquote(p);
    } else if let Some(rest) = line.strip_prefix("index ") {
        let ids = rest.split(' ').next().unwrap_or("");
        if let Some((_, b)) = ids.split_once("..") {
            f.blob_sha = if b == ZERO {
                String::new()
            } else {
                b.to_string()
            };
        }
    } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
        f.binary = true;
    } else if let Some(p) = line.strip_prefix("+++ ") {
        if p != "/dev/null" {
            f.path = strip_side(&unquote(p));
        }
    } else if let Some(p) = line.strip_prefix("--- ") {
        if p != "/dev/null" && f.status != FileStatus::Renamed {
            let old = strip_side(&unquote(p));
            if old != f.path {
                f.old_path = Some(old);
            }
        }
    } else if let Some(rest) = line.strip_prefix("@@ ") {
        // @@ -a,b +c,d @@ header
        let (ranges, header) = rest.split_once(" @@").unwrap_or((rest, ""));
        let mut it = ranges.split(' ');
        let (os, ol) = range(it.next().unwrap_or("-0").trim_start_matches('-'));
        let (ns, nl) = range(it.next().unwrap_or("+0").trim_start_matches('+'));
        *old_no = os;
        *new_no = ns;
        *hunk = Some(Hunk {
            old_start: os,
            old_lines: ol,
            new_start: ns,
            new_lines: nl,
            header: header.trim().to_string(),
            lines: Vec::new(),
        });
    }
}

fn finalize(mut f: DiffFile) -> DiffFile {
    if f.status == FileStatus::Deleted {
        f.blob_sha.clear();
    }
    if f.status == FileStatus::Modified && f.old_path.is_some() {
        f.status = FileStatus::Renamed;
    }
    let n: usize = f.hunks.iter().map(|h| h.lines.len()).sum();
    if n > MAX_DIFF_LINES {
        f.too_large = true;
        f.hunks.clear();
    }
    f
}

fn range(s: &str) -> (u32, u32) {
    match s.split_once(',') {
        Some((a, b)) => (a.parse().unwrap_or(0), b.parse().unwrap_or(0)),
        None => (s.parse().unwrap_or(0), 1),
    }
}

fn strip_side(p: &str) -> String {
    p.strip_prefix("a/")
        .or_else(|| p.strip_prefix("b/"))
        .unwrap_or(p)
        .to_string()
}

/// `a/x b/y` (paths with spaces are ambiguous; `---`/`+++` lines and
/// rename headers correct them).
fn split_git_paths(rest: &str) -> (String, String) {
    if rest.starts_with('"') {
        let parts: Vec<String> = split_quoted(rest);
        if parts.len() == 2 {
            return (strip_side(&parts[0]), strip_side(&parts[1]));
        }
    }
    // Same path on both sides: "a/P b/P", so the halves are equal length.
    let n = rest.len();
    if n % 2 == 1 {
        let (a, b) = (&rest[..n / 2], &rest[n / 2 + 1..]);
        if strip_side(a) == strip_side(b) {
            return (strip_side(a), strip_side(b));
        }
    }
    match rest.find(" b/") {
        Some(i) => (strip_side(&rest[..i]), strip_side(&rest[i + 1..])),
        None => (strip_side(rest), strip_side(rest)),
    }
}

fn split_quoted(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        if rest.starts_with('"') {
            let mut end = 1;
            let b = rest.as_bytes();
            while end < b.len() && b[end] != b'"' {
                if b[end] == b'\\' {
                    end += 1;
                }
                end += 1;
            }
            out.push(unquote(&rest[..(end + 1).min(rest.len())]));
            rest = rest[(end + 1).min(rest.len())..].trim_start();
        } else {
            let end = rest.find(' ').unwrap_or(rest.len());
            out.push(rest[..end].to_string());
            rest = rest[end..].trim_start();
        }
    }
    out
}

/// Git's C-style quoting of unusual paths.
fn unquote(p: &str) -> String {
    let p = p.trim_end_matches('\t');
    let Some(inner) = p.strip_prefix('"').and_then(|x| x.strip_suffix('"')) else {
        return p.to_string();
    };
    let mut out = Vec::new();
    let b = inner.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            let c = b[i + 1];
            if c.is_ascii_digit()
                && i + 4 <= b.len()
                && let Ok(v) = u8::from_str_radix(&inner[i + 1..i + 4], 8)
            {
                out.push(v);
                i += 4;
                continue;
            }
            out.push(match c {
                b'n' => b'\n',
                b't' => b'\t',
                other => other,
            });
            i += 2;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Lines `start..=end` (1-based) of `text`.
pub fn lines_of(text: &str, start: u32, end: u32) -> Option<Vec<&str>> {
    let lines: Vec<&str> = text.lines().collect();
    let (s, e) = (start.max(1) as usize - 1, end as usize);
    (s < e && e <= lines.len()).then(|| lines[s..e].to_vec())
}

/// Where `block` (whole lines) now is in `text`: the occurrence nearest to
/// `near` (1-based start).
pub fn find_block(text: &str, block: &[&str], near: u32) -> Option<u32> {
    if block.is_empty() {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut best: Option<u32> = None;
    for i in 0..lines.len().saturating_sub(block.len() - 1) {
        if lines[i..i + block.len()] == *block {
            let at = i as u32 + 1;
            if best.is_none_or(|b| at.abs_diff(near) < b.abs_diff(near)) {
                best = Some(at);
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs
index 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,4 @@ fn main()
 one
-two
+deux
+drei
 three
diff --git a/new.txt b/new.txt
new file mode 100644
index 0000000000000000000000000000000000000000..3333333333333333333333333333333333333333
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+hello
\\ No newline at end of file
diff --git a/old.rs b/moved.rs
similarity index 90%
rename from old.rs
rename to moved.rs
index 4444444444444444444444444444444444444444..5555555555555555555555555555555555555555 100644
--- a/old.rs
+++ b/moved.rs
@@ -5,2 +5,2 @@
-x
+y
 z
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 6666666666666666666666666666666666666666..0000000000000000000000000000000000000000
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/img.png b/img.png
index 7777777777777777777777777777777777777777..8888888888888888888888888888888888888888 100644
Binary files a/img.png and b/img.png differ
";

    #[test]
    fn parses_a_unified_diff() {
        let f = parse(DIFF);
        assert_eq!(f.len(), 5);
        assert_eq!(f[0].path, "src/a.rs");
        assert_eq!((f[0].additions, f[0].deletions), (2, 1));
        assert_eq!(f[0].hunks[0].header, "fn main()");
        let l = &f[0].hunks[0].lines;
        assert_eq!((l[0].old, l[0].new), (Some(1), Some(1)));
        assert_eq!(
            (l[1].kind, l[1].old, l[1].new),
            (LineKind::Del, Some(2), None)
        );
        assert_eq!((l[2].kind, l[2].new), (LineKind::Add, Some(2)));
        assert_eq!((l[4].old, l[4].new), (Some(3), Some(4)));
        assert_eq!(f[0].blob_sha, "2222222222222222222222222222222222222222");
        assert_eq!(f[1].status, FileStatus::Added);
        assert_eq!(f[1].hunks[0].lines.len(), 1);
        assert_eq!(f[2].status, FileStatus::Renamed);
        assert_eq!(f[2].path, "moved.rs");
        assert_eq!(f[2].old_path.as_deref(), Some("old.rs"));
        assert_eq!(f[2].hunks[0].lines[2].new, Some(6));
        assert_eq!(f[3].status, FileStatus::Deleted);
        assert_eq!(f[3].blob_sha, "");
        assert!(f[4].binary);
    }

    #[test]
    fn blocks_move() {
        let t = "a\nb\nc\nb\nc\n";
        assert_eq!(lines_of(t, 2, 3).unwrap(), vec!["b", "c"]);
        assert_eq!(find_block(t, &["b", "c"], 4), Some(4));
        assert_eq!(find_block(t, &["b", "c"], 1), Some(2));
        assert_eq!(find_block(t, &["q"], 1), None);
        assert_eq!(unquote("\"sp\\303\\251c ial\""), "spéc ial");
    }
}
