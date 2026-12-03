//! What review threads are told (REVIEW-SPEC §6), and the export (§9.2).

use burrow_protocol::review::{
    Comment, CommentKind, DiffFile, FileStatus, Review, Side, SourceKind,
};

/// The root thread's first message: what this is, the sandbox, the change,
/// and the digest request ending in a `burrow-tour` block (§6.1).
pub fn primer(r: &Review, files: &[DiffFile], log: &str, agent_cwd: &str) -> String {
    let mut s = String::new();
    s.push_str(
        "You are helping me review a code change. This is a read-only code review: your job is to \
         help me understand the change, find the reasons behind its decisions, and spot problems. \
         You do not change the reviewed code.\n\n",
    );
    s.push_str("## Rules\n\n");
    s.push_str(&format!(
        "- The reviewed code is in `{}`. It is **read-only**: do not edit, create or delete files \
         there (not with tools, not from the shell). Burrow checks it against the change after \
         every turn.\n",
        r.code_path
    ));
    s.push_str(&format!(
        "- Write anything you need (scripts, mocks, benchmarks, notes) in your scratch directory \
         `{}`.\n",
        r.scratch_path
    ));
    s.push_str("- Running tests, scripts and read-only commands is fine.\n");
    if agent_cwd != r.code_path {
        s.push_str(&format!(
            "- Your working directory is the scratch directory; read the code at `{}`.\n",
            r.code_path
        ));
    }
    s.push_str(
        "- When you point at code, write `path:line` (or `path:start-end`) relative to the \
         reviewed code's root, so I can click it.\n\n",
    );
    s.push_str("## The change\n\n");
    match r.source_kind {
        SourceKind::Uncommitted => {
            s.push_str(&format!(
                "The uncommitted changes in `{}` against `HEAD` ({}). See them with `git diff \
                 HEAD` (new files are untracked).\n",
                r.repo_path,
                short(&r.head_sha)
            ));
        }
        _ => {
            if let Some(u) = &r.pr_url {
                s.push_str(&format!("Pull request: {u}\n"));
            }
            s.push_str(&format!(
                "Source `{}` into target `{}`. Merge-base `{}`, head `{}`. In the worktree the \
                 whole change shows as uncommitted changes: `git diff` and `git status` show \
                 exactly the PR (or `git diff {} {}`).\n\n",
                r.source_ref,
                r.target_ref,
                r.merge_base_sha,
                r.head_sha,
                short(&r.merge_base_sha),
                short(&r.head_sha)
            ));
            if !log.trim().is_empty() {
                s.push_str("Commits:\n\n```\n");
                s.push_str(log.trim());
                s.push_str("\n```\n");
            }
        }
    }
    s.push_str("\nChanged files:\n\n");
    for f in files {
        let st = match f.status {
            FileStatus::Added => "added",
            FileStatus::Modified => "modified",
            FileStatus::Deleted => "deleted",
            FileStatus::Renamed => "renamed",
        };
        match &f.old_path {
            Some(o) if f.status == FileStatus::Renamed => s.push_str(&format!(
                "- `{o}` → `{}` ({st}, +{} −{})\n",
                f.path, f.additions, f.deletions
            )),
            _ => s.push_str(&format!(
                "- `{}` ({st}, +{} −{}){}\n",
                f.path,
                f.additions,
                f.deletions,
                if f.binary { ", binary" } else { "" }
            )),
        }
    }
    if files.is_empty() {
        s.push_str("(none)\n");
    }
    if !r.context_text.trim().is_empty() {
        s.push_str("\n## Context from me\n\n");
        s.push_str(r.context_text.trim());
        s.push('\n');
    }
    s.push_str(
        "\n## First: a digest\n\nRead the change (the diff and whatever code around it you need), \
         then answer:\n\n\
         1. **Purpose**: what problem does this solve, or what feature does it add?\n\
         2. **Approach**: how, in short.\n\
         3. **Stands out**: risks, surprises, decisions worth asking about.\n\
         4. **Reading order**: which files to read in which order. End your answer with exactly \
         one fenced block in this format, listing changed files (paths relative to the code's \
         root) with one line each on why to read it there:\n\n\
         ```burrow-tour\n\
         [\n  {\"path\": \"src/foo.rs\", \"note\": \"Start here: the new entry point.\"},\n  \
         {\"path\": \"src/bar.rs\", \"note\": \"Called by foo; the core change.\"}\n]\n\
         ```\n\n\
         Afterwards I'll ask about specific lines; each question is a branch of this conversation.\n",
    );
    s
}

/// An Ask branch's first message (§6.2). `context` is the surrounding hunk
/// or ±20 lines, as `(first line number, lines)`.
pub fn ask(c: &Comment, selected: &[String], context: Option<(u32, Vec<String>)>) -> String {
    let side = match c.side {
        Side::Old => "before the change (merge-base)",
        Side::New => "after the change (head)",
    };
    let range = if c.line_start == c.line_end {
        format!("line {}", c.line_start)
    } else {
        format!("lines {}-{}", c.line_start, c.line_end)
    };
    let mut s = format!("About `{}`, {range}, {side}:\n\n", loc(c));
    let quote_is_lines = c.quote.trim().is_empty() || c.quote.trim() == selected.join("\n").trim();
    s.push_str("```\n");
    s.push_str(&selected.join("\n"));
    s.push_str("\n```\n");
    if !quote_is_lines {
        s.push_str(&format!(
            "\nIn particular: `{}`\n",
            c.quote.trim().replace('`', "'")
        ));
    }
    if let Some((first, lines)) = context.filter(|(_, l)| !l.is_empty()) {
        s.push_str(&format!(
            "\nAround it (from line {first}):\n\n```\n{}\n```\n",
            lines.join("\n")
        ));
    }
    s.push_str(&format!("\n{}\n\n", c.body.trim()));
    s.push_str("Start your answer with a one-line TL;DR.");
    s
}

/// `path:line` or `path:start-end`.
pub fn loc(c: &Comment) -> String {
    if c.line_start == c.line_end {
        format!("{}:{}", c.path, c.line_start)
    } else {
        format!("{}:{}-{}", c.path, c.line_start, c.line_end)
    }
}

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}

/// A card's summary from a reply's first line: markup and a `TL;DR` label
/// removed, cut to about 120 characters (§6.3).
pub fn summary(first_line: &str) -> String {
    let mut s = first_line.trim();
    s = s.trim_start_matches(['#', '>', '-', '*', ' ']);
    for p in ["TL;DR:", "TL;DR", "TLDR:", "TLDR", "tl;dr:", "Tl;dr:"] {
        if let Some(rest) = s.strip_prefix(p) {
            s = rest;
            break;
        }
    }
    let s = s.trim_start_matches(['*', '_', ':', ' ', '—', '-']).trim();
    let s = s.replace("**", "");
    let s = s.trim();
    if s.chars().count() > 120 {
        let cut: String = s.chars().take(119).collect();
        format!("{}…", cut.trim_end())
    } else {
        s.to_string()
    }
}

/// Sections 1–2 of a digest (purpose and approach): the reply up to its
/// third section, without the tour block.
pub fn digest_summary(digest: &str) -> String {
    let mut out = Vec::new();
    let mut in_tour = false;
    for line in digest.lines() {
        let t = line.trim_start();
        if t.starts_with("```") && t.contains(burrow_protocol::review::TOUR_FENCE) {
            in_tour = true;
            continue;
        }
        if in_tour {
            if t.starts_with("```") {
                in_tour = false;
            }
            continue;
        }
        let low = t.to_lowercase();
        let third = low.starts_with("3.")
            || low.starts_with("## 3")
            || low.starts_with("### 3")
            || low.starts_with("**3")
            || ((low.starts_with('#') || low.starts_with("**")) && low.contains("stand"));
        if third && !out.is_empty() {
            break;
        }
        out.push(line);
    }
    out.join("\n").trim().to_string()
}

/// The markdown review (§9.2). `questions`: each Ask with its thread title.
pub fn export(r: &Review, digest: Option<&str>, titles: &dyn Fn(&str) -> Option<String>) -> String {
    let mut s = match r.source_kind {
        SourceKind::Uncommitted => format!(
            "# Review: {} (uncommitted changes on {})\n",
            r.title,
            short(&r.head_sha)
        ),
        _ => format!(
            "# Review: {} ({} → {}, {})\n",
            r.title,
            r.source_ref,
            r.target_ref,
            short(&r.head_sha)
        ),
    };
    if let Some(u) = &r.pr_url {
        s.push_str(&format!("\n{u}\n"));
    }
    if let Some(d) = digest.map(digest_summary).filter(|d| !d.is_empty()) {
        s.push_str("\n## Summary\n\n");
        s.push_str(&d);
        s.push('\n');
    }
    let notes: Vec<&Comment> = r
        .comments
        .iter()
        .filter(|c| c.kind == CommentKind::Note)
        .collect();
    if !notes.is_empty() {
        s.push_str("\n## Notes\n\n");
        for c in notes {
            s.push_str(&format!("- `{}` — {}\n", loc(c), one_para(&c.body)));
            let q = c.quote.trim();
            if !q.is_empty() {
                for l in q.lines().take(12) {
                    s.push_str(&format!("  > {l}\n"));
                }
            }
        }
    }
    let asks: Vec<&Comment> = r
        .comments
        .iter()
        .filter(|c| c.kind == CommentKind::Ask && c.thread_id.is_some())
        .collect();
    if !asks.is_empty() {
        s.push_str("\n## Questions asked\n\n");
        for c in asks {
            let answer = c.summary.as_deref().unwrap_or("(no answer yet)");
            let title = c
                .thread_id
                .as_deref()
                .and_then(titles)
                .unwrap_or_else(|| "untitled".into());
            s.push_str(&format!(
                "- `{}` — {} → {} (thread: {})\n",
                loc(c),
                one_para(&c.body),
                answer,
                title
            ));
        }
    }
    s
}

fn one_para(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries() {
        assert_eq!(
            summary("**TL;DR:** It caches the result."),
            "It caches the result."
        );
        assert_eq!(summary("TL;DR — no, it's fine"), "no, it's fine");
        assert_eq!(summary("Plain answer"), "Plain answer");
        let long = "x".repeat(300);
        assert_eq!(summary(&long).chars().count(), 120);
    }

    #[test]
    fn digest_summary_stops_at_section_three() {
        let d = "## 1. Purpose\nAdds X.\n\n## 2. Approach\nBy Y.\n\n## 3. Stands out\nZ\n\n```burrow-tour\n[]\n```";
        assert_eq!(
            digest_summary(d),
            "## 1. Purpose\nAdds X.\n\n## 2. Approach\nBy Y."
        );
        let d2 = "1. **Purpose**: a\n2. **Approach**: b\n3. **Stands out**: c";
        assert_eq!(digest_summary(d2), "1. **Purpose**: a\n2. **Approach**: b");
    }
}
