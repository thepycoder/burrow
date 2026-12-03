//! Git for reviews (REVIEW-SPEC §5.2): the system `git` binary, never a
//! library, as with `claude` and `ssh`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::process::Command;

/// Output of one git command.
pub struct Out {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Out {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn line(&self) -> String {
        self.text().trim().to_string()
    }
}

/// Runs `git -C <dir> <args>`; never prompts (credentials come from the
/// user's helpers or ssh agent).
pub async fn run(dir: &Path, args: &[&str]) -> Result<Out> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("run git")?;
    Ok(Out {
        ok: out.status.success(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

/// [`run`], failing with git's message unless it succeeds.
pub async fn ok(dir: &Path, args: &[&str]) -> Result<Out> {
    let out = run(dir, args).await?;
    if !out.ok {
        bail!("git {}: {}", args.join(" "), out.stderr);
    }
    Ok(out)
}

/// The top level of the repository `dir` is in.
pub async fn toplevel(dir: &Path) -> Result<PathBuf> {
    let out = run(dir, &["rev-parse", "--show-toplevel"]).await?;
    if !out.ok {
        bail!("{} is not in a git repository", dir.display());
    }
    Ok(PathBuf::from(out.line()))
}

/// The commit `rev` names, or `None`.
pub async fn commit(dir: &Path, rev: &str) -> Result<Option<String>> {
    let spec = format!("{rev}^{{commit}}");
    let out = run(dir, &["rev-parse", "--verify", "--quiet", &spec]).await?;
    Ok(out.ok.then(|| out.line()).filter(|s| !s.is_empty()))
}

pub async fn current_branch(dir: &Path) -> String {
    match run(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await {
        Ok(o) if o.ok => o.line(),
        _ => String::new(),
    }
}

pub async fn remotes(dir: &Path) -> Vec<String> {
    match run(dir, &["remote"]).await {
        Ok(o) if o.ok => o.text().lines().map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

/// `origin` if the repo has it, else its only remote, else none.
pub async fn default_remote(dir: &Path) -> Option<String> {
    let r = remotes(dir).await;
    if r.iter().any(|x| x == "origin") {
        return Some("origin".into());
    }
    r.into_iter().next()
}

/// The remote's default branch as last fetched (`<remote>/HEAD`), else
/// `main` or `master`, whichever exists.
pub async fn default_target(dir: &Path, remote: Option<&str>) -> String {
    if let Some(r) = remote {
        let head = format!("refs/remotes/{r}/HEAD");
        if let Ok(o) = run(dir, &["symbolic-ref", "--quiet", "--short", &head]).await
            && o.ok
        {
            let full = o.line();
            if let Some(b) = full.strip_prefix(&format!("{r}/")) {
                return b.to_string();
            }
        }
    }
    for b in ["main", "master", "develop", "trunk"] {
        let local = format!("refs/heads/{b}");
        if commit(dir, &local).await.ok().flatten().is_some() {
            return b.into();
        }
        if let Some(r) = remote {
            let rb = format!("refs/remotes/{r}/{b}");
            if commit(dir, &rb).await.ok().flatten().is_some() {
                return b.into();
            }
        }
    }
    "main".into()
}

/// Makes `dst` (a private ref) point at `rev` as found on `remote`
/// (fetched) or, failing that, locally (a local branch, a remote-tracking
/// one, a sha). Returns the commit.
pub async fn resolve_into(
    dir: &Path,
    remote: Option<&str>,
    rev: &str,
    dst: &str,
) -> Result<String> {
    let mut why = String::new();
    if let Some(r) = remote {
        let refspec = format!("+{rev}:{dst}");
        let out = run(dir, &["fetch", "--quiet", "--no-tags", r, &refspec]).await?;
        if out.ok
            && let Some(sha) = commit(dir, dst).await?
        {
            return Ok(sha);
        }
        why = out.stderr;
    }
    let mut candidates = vec![rev.to_string()];
    if let Some(r) = remote {
        candidates.push(format!("refs/remotes/{r}/{rev}"));
    }
    for c in candidates {
        if let Some(sha) = commit(dir, &c).await? {
            ok(dir, &["update-ref", dst, &sha]).await?;
            return Ok(sha);
        }
    }
    if why.is_empty() {
        bail!("{rev} names no commit in {}", dir.display());
    }
    bail!(
        "{rev}: not on {} ({why}) nor here",
        remote.unwrap_or("the remote")
    )
}

pub async fn merge_base(dir: &Path, a: &str, b: &str) -> Result<String> {
    let out = ok(dir, &["merge-base", a, b])
        .await
        .context("the branches share no history")?;
    Ok(out.line())
}

/// NUL-separated output as strings.
pub fn split_z(out: &Out) -> Vec<String> {
    out.stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Files the diff `base..head` adds (renames count as added: their new
/// path is new to the index).
pub async fn added_files(dir: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let out = ok(
        dir,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            "--diff-filter=A",
            base,
            head,
        ],
    )
    .await?;
    Ok(split_z(&out))
}

/// Puts the worktree `wt` in the R5 state: files are `head`, the index is
/// `base` with the PR's new files marked intent-to-add, so git (and any
/// editor) sees the whole PR as uncommitted changes.
pub async fn set_pr_state(wt: &Path, base: &str, head: &str) -> Result<()> {
    ok(wt, &["reset", "--quiet", "--hard", head]).await?;
    ok(wt, &["clean", "-fdq"]).await?;
    ok(wt, &["reset", "--quiet", "--mixed", base]).await?;
    let added = added_files(wt, base, head).await?;
    for chunk in added.chunks(200) {
        let mut args = vec!["add", "-N", "--"];
        args.extend(chunk.iter().map(String::as_str));
        ok(wt, &args).await?;
    }
    Ok(())
}

/// Creates the worktree `wt` of `repo` at `head`, in the R5 state.
pub async fn add_worktree(repo: &Path, wt: &Path, base: &str, head: &str) -> Result<()> {
    if let Some(parent) = wt.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let wt_s = wt.to_string_lossy();
    ok(
        repo,
        &["worktree", "add", "--quiet", "--detach", &wt_s, head],
    )
    .await?;
    set_pr_state(wt, base, head).await
}

pub async fn remove_worktree(repo: &Path, wt: &Path) -> Result<()> {
    let wt_s = wt.to_string_lossy();
    let out = run(repo, &["worktree", "remove", "--force", &wt_s]).await?;
    if !out.ok && wt.exists() {
        std::fs::remove_dir_all(wt).ok();
    }
    run(repo, &["worktree", "prune"]).await.ok();
    Ok(())
}

/// Worktree files that differ from `head` (R6 integrity): edits, and files
/// git doesn't know of (ignored ones aside).
pub async fn dirty_files(wt: &Path, head: &str) -> Result<Vec<String>> {
    let mut files = split_z(&ok(wt, &["diff", "--name-only", "-z", head]).await?);
    files.extend(split_z(
        &ok(wt, &["ls-files", "-z", "--others", "--exclude-standard"]).await?,
    ));
    files.sort();
    files.dedup();
    Ok(files)
}

/// The file at `rev:path`, or `None` when it doesn't exist there.
pub async fn show(dir: &Path, rev: &str, path: &str) -> Result<Option<Vec<u8>>> {
    let spec = format!("{rev}:{path}");
    let out = run(dir, &["show", &spec]).await?;
    Ok(out.ok.then_some(out.stdout))
}

/// Blob id of a file on disk.
pub async fn hash_object(dir: &Path, path: &str) -> String {
    match run(dir, &["hash-object", "--", path]).await {
        Ok(o) if o.ok => o.line(),
        _ => String::new(),
    }
}
