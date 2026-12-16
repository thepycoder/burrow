//! Where a thread's agent works now ([`Workspace`]), from what its tool
//! calls touch (`burrow_adapter::touch`). Agents leave the folder they
//! started in, for a git worktree above all, and only their calls say so.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use burrow_adapter::ParsedSession;
use burrow_adapter::claude::transcript::RecKind;
use burrow_protocol::Workspace;

/// How many changed files [`Workspace::files`] lists.
const FILES: usize = 8;

/// How many projects [`Workspace::others`] lists.
const OTHERS: usize = 5;

/// A folder with this many git repositories right in it is a folder of
/// projects (`~/Projects`), not a project.
const REPOS: usize = 3;

/// The workspace of a session started in `cwd`.
///
/// The project is the one of the last file it changed, or the one its own
/// records say it moved to after that. An agent that changes no files with
/// its tools (but maybe in its commands) works where its last command
/// went, and one that only reads, where the last file it read is. Files in
/// no project (notes in the home folder, scratch files in `/tmp`) say
/// nothing.
///
/// Looks at folders on disk, which may be slow (network shares): not for
/// an async task.
pub fn of(parsed: &ParsedSession, cwd: &Path) -> Workspace {
    within(parsed, cwd, dirs::home_dir())
}

fn within(parsed: &ParsedSession, cwd: &Path, home: Option<PathBuf>) -> Workspace {
    let mut roots = Roots {
        cwd,
        home,
        known: HashMap::new(),
        holders: HashMap::new(),
    };
    let start = roots.of(cwd).unwrap_or_else(|| cwd.to_path_buf());
    // Calls that failed or were refused changed nothing.
    let failed: std::collections::HashSet<&str> = parsed
        .chain
        .iter()
        .filter_map(|r| match &r.kind {
            RecKind::ToolResult {
                tool_use_id,
                is_error: true,
            } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();

    // Every project it worked in, in order.
    let mut worked: Vec<PathBuf> = Vec::new();
    let mut edited = false;
    let mut seen: Option<PathBuf> = None;
    let mut in_dir = Some(start.clone());
    let mut files: Vec<PathBuf> = Vec::new();
    for r in &parsed.chain {
        let (RecKind::ToolUse { tool_use_id, .. }, Some(t)) = (&r.kind, &r.touch) else {
            continue;
        };
        if let Some(d) = &t.dir {
            let root = roots.of(&roots.path(d));
            if root != in_dir {
                worked.extend(root.clone());
                in_dir = root;
            }
        }
        if failed.contains(tool_use_id.as_str()) {
            continue;
        }
        // Once it edits files, a command elsewhere is but a look.
        if !edited && let Some(d) = &t.cd {
            worked.extend(roots.of(&roots.path(d)));
        }
        for f in &t.files {
            let path = roots.path(f);
            // A folder can be "viewed" too; it is its own place to look.
            let Some(root) = (if t.edit {
                path.parent().and_then(|p| roots.of(p))
            } else {
                roots.of(&path)
            }) else {
                continue;
            };
            if t.edit {
                edited = true;
                worked.push(root);
                files.push(path);
            } else {
                seen = Some(root);
            }
        }
    }
    let folder = worked.last().cloned().or(seen).unwrap_or(start);
    let main = main_checkout(&folder);
    let mut others: Vec<PathBuf> = Vec::new();
    for w in worked.into_iter().rev() {
        if w != folder && Some(&w) != main.as_ref() && !others.contains(&w) {
            others.push(w);
        }
    }
    others.truncate(OTHERS);
    let text = |p: PathBuf| p.to_string_lossy().into_owned();
    let mut recent: Vec<String> = Vec::new();
    for f in files.into_iter().rev() {
        let s = f.to_string_lossy().into_owned();
        if !recent.contains(&s) && f.is_file() {
            recent.push(s);
            if recent.len() == FILES {
                break;
            }
        }
    }
    Workspace {
        folder: text(folder),
        main: main.map(text),
        others: others.into_iter().map(text).collect(),
        files: recent,
    }
}

struct Roots<'a> {
    cwd: &'a Path,
    home: Option<PathBuf>,
    /// The project of each folder looked up so far.
    known: HashMap<PathBuf, Option<PathBuf>>,
    /// Whether each folder looked at holds projects ([`REPOS`]).
    holders: HashMap<PathBuf, bool>,
}

impl Roots<'_> {
    /// A path as an agent writes it, made absolute and without `.`/`..`.
    fn path(&self, p: &str) -> PathBuf {
        let p = match (p.strip_prefix('~'), &self.home) {
            (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => {
                h.join(rest.trim_start_matches('/'))
            }
            _ => self.cwd.join(p),
        };
        let mut out = PathBuf::new();
        for c in p.components() {
            match c {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                c => out.push(c),
            }
        }
        out
    }

    /// The project `path` is in: its git root. Outside git, the session's
    /// folder when that holds it, or the folder it is under in a folder of
    /// projects. A removed worktree's is the repository it was in.
    fn of(&mut self, path: &Path) -> Option<PathBuf> {
        if let Some(r) = self.known.get(path) {
            return r.clone();
        }
        let git = path
            .ancestors()
            // A repository of the whole home folder (dotfiles) is no project.
            .take_while(|a| Some(*a) != self.home.as_deref())
            .find(|a| a.join(".git").exists())
            .map(Path::to_path_buf);
        let root = git.or_else(|| self.outside_git(path));
        self.known.insert(path.to_path_buf(), root.clone());
        root
    }

    fn outside_git(&mut self, path: &Path) -> Option<PathBuf> {
        let cwd = self.cwd;
        // The outermost folder of projects: a project can hold a few
        // repositories too. Only under the home folder, or the session's.
        let mut holder = None;
        for a in path.ancestors() {
            let at_home = self
                .home
                .as_deref()
                .is_some_and(|h| a != h && a.starts_with(h) && !hidden(a, h));
            if (at_home || a == cwd) && self.holds_projects(a) {
                holder = Some(a);
            }
        }
        // A session started in a project's folder is about that project.
        if path.starts_with(cwd) && holder.is_none_or(|h| h != cwd && cwd.starts_with(h)) {
            return Some(cwd.to_path_buf());
        }
        let holder = holder?;
        let inside = holder.join(path.strip_prefix(holder).ok()?.components().next()?);
        (!hidden(&inside, holder) && inside.is_dir()).then_some(inside)
    }

    fn holds_projects(&mut self, dir: &Path) -> bool {
        if let Some(h) = self.holders.get(dir) {
            return *h;
        }
        let holds = std::fs::read_dir(dir).is_ok_and(|d| {
            d.flatten()
                .filter(|e| e.path().join(".git").exists())
                .take(REPOS)
                .count()
                == REPOS
        });
        self.holders.insert(dir.to_path_buf(), holds);
        holds
    }
}

/// Whether a folder on the way from `base` to `path` is a hidden one.
fn hidden(path: &Path, base: &Path) -> bool {
    path.strip_prefix(base).is_ok_and(|p| {
        p.components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    })
}

/// The main checkout of the linked git worktree at `root`; `None` when it
/// isn't one. (A worktree's `.git` is a file that points into the main
/// checkout's `.git/worktrees`; a submodule's points into `.git/modules`.)
fn main_checkout(root: &Path) -> Option<PathBuf> {
    let git = root.join(".git");
    if !git.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(git).ok()?;
    let dir = root.join(text.trim().strip_prefix("gitdir:")?.trim());
    let dir = dir.canonicalize().unwrap_or(dir);
    let worktrees = dir.parent()?;
    let git = worktrees.parent()?;
    (worktrees.ends_with("worktrees") && git.ends_with(".git"))
        .then(|| git.parent().map(Path::to_path_buf))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;

    /// A project with a linked worktree, another project, and no git.
    struct Dirs(tempfile::TempDir);

    impl Dirs {
        fn new() -> Self {
            let d = tempfile::tempdir().unwrap();
            let p = d.path();
            fs::create_dir_all(p.join("main/.git/worktrees/wt")).unwrap();
            fs::create_dir_all(p.join("main/src")).unwrap();
            fs::create_dir_all(p.join("main/.claude/worktrees/wt/src")).unwrap();
            fs::write(
                p.join("main/.claude/worktrees/wt/.git"),
                format!("gitdir: {}\n", p.join("main/.git/worktrees/wt").display()),
            )
            .unwrap();
            fs::create_dir_all(p.join("other/.git")).unwrap();
            fs::create_dir_all(p.join("plain/sub")).unwrap();
            for f in [
                "main/src/a.rs",
                "main/.claude/worktrees/wt/src/a.rs",
                "other/b.rs",
                "plain/sub/c.txt",
                "loose.txt",
            ] {
                fs::write(p.join(f), "x").unwrap();
            }
            Dirs(d)
        }
        fn p(&self, rel: &str) -> String {
            self.0.path().join(rel).to_string_lossy().into_owned()
        }
        /// The workspace after `calls`: (tool, input, the folder Claude
        /// Code says it is in, failed).
        fn after(&self, cwd: &str, calls: &[(&str, Value, &str, bool)]) -> Workspace {
            let mut log = String::new();
            let mut parent = Value::Null;
            for (i, (name, input, dir, failed)) in calls.iter().enumerate() {
                let (u, r) = (format!("u{i}"), format!("r{i}"));
                for v in [
                    json!({"type": "assistant", "uuid": u, "parentUuid": parent, "cwd": self.p(dir),
                        "message": {"id": u, "content": [
                            {"type": "tool_use", "id": u, "name": name, "input": input}]}}),
                    json!({"type": "user", "uuid": r, "parentUuid": u, "cwd": self.p(dir),
                        "message": {"content": [
                            {"type": "tool_result", "tool_use_id": u, "is_error": failed, "content": "x"}]}}),
                ] {
                    log.push_str(&format!("{v}\n"));
                }
                parent = json!(r);
            }
            within(
                &ParsedSession::parse_str(&log),
                &self.0.path().join(cwd),
                Some(self.0.path().to_path_buf()),
            )
        }
    }

    #[test]
    fn the_last_changed_files_project() {
        let d = Dirs::new();
        let wt = "main/.claude/worktrees/wt";
        let edit = |p: &str| ("Edit", json!({"file_path": d.p(p)}), "main", false);
        // Nothing done yet: where it started, up at the git root.
        let w = d.after("main/src", &[]);
        assert_eq!((w.folder, w.main), (d.p("main"), None));
        // In a worktree, although the agent's own folder never changed.
        let w = d.after(
            "main",
            &[edit("main/src/a.rs"), edit(&format!("{wt}/src/a.rs"))],
        );
        assert_eq!(w.folder, d.p(wt));
        assert_eq!(
            w.main.map(|m| fs::canonicalize(m).unwrap()),
            Some(fs::canonicalize(d.p("main")).unwrap())
        );
        assert_eq!(
            w.files,
            [d.p(&format!("{wt}/src/a.rs")), d.p("main/src/a.rs")]
        );
        // Files outside any project don't count, nor do reads after an
        // edit, refused edits or files that are gone.
        let w = d.after(
            "main",
            &[
                edit("other/b.rs"),
                edit("loose.txt"),
                edit("other/gone.rs"),
                (
                    "Read",
                    json!({"file_path": d.p("main/src/a.rs")}),
                    "main",
                    false,
                ),
                (
                    "Edit",
                    json!({"file_path": d.p("main/src/a.rs")}),
                    "main",
                    true,
                ),
            ],
        );
        assert_eq!((w.folder, w.files), (d.p("other"), vec![d.p("other/b.rs")]));
    }

    #[test]
    fn the_folder_it_moved_to() {
        let d = Dirs::new();
        let wt = "main/.claude/worktrees/wt";
        let ls = |dir| ("Bash", json!({"command": "ls"}), dir, false);
        // Moved after an edit, with nothing changed there yet.
        let w = d.after(
            "main",
            &[
                (
                    "Edit",
                    json!({"file_path": d.p("main/src/a.rs")}),
                    "main",
                    false,
                ),
                ls(wt),
            ],
        );
        assert_eq!(w.folder, d.p(wt));
        // Its own subfolder isn't a move; a folder of no project neither.
        assert_eq!(
            d.after("main", &[ls("main/src"), ls("")]).folder,
            d.p("main")
        );
        // Back again.
        assert_eq!(d.after("main", &[ls(wt), ls("main")]).folder, d.p("main"));
    }

    #[test]
    fn commands_and_reads_when_nothing_changed() {
        let d = Dirs::new();
        let read = (
            "Read",
            json!({"file_path": d.p("other/b.rs")}),
            "main",
            false,
        );
        assert_eq!(d.after("main", &[read.clone()]).folder, d.p("other"));
        let cd = format!("cd {} && ls", d.p("main/.claude/worktrees/wt"));
        let w = d.after(
            "main",
            &[("Bash", json!({"command": cd}), "main", false), read],
        );
        assert_eq!(w.folder, d.p("main/.claude/worktrees/wt"));
    }

    #[test]
    fn outside_git_it_is_the_sessions_folder() {
        let d = Dirs::new();
        let w = d.after(
            "plain",
            &[(
                "Write",
                json!({"file_path": d.p("plain/sub/c.txt")}),
                "plain",
                false,
            )],
        );
        assert_eq!(w.folder, d.p("plain"));
        assert_eq!(w.files, [d.p("plain/sub/c.txt")]);
    }

    #[test]
    fn a_removed_worktree_is_its_repository_again() {
        let d = Dirs::new();
        let wt = "main/.claude/worktrees/wt";
        fs::remove_dir_all(d.p(wt)).unwrap();
        let w = d.after(
            "main",
            &[(
                "Edit",
                json!({"file_path": d.p(&format!("{wt}/src/a.rs"))}),
                wt,
                false,
            )],
        );
        assert_eq!((w.folder, w.main, w.files), (d.p("main"), None, vec![]));
    }

    /// A folder of projects, some of them without git.
    fn many() -> Dirs {
        let d = Dirs::new();
        for p in [
            "x/.git", "y/.git", "z/.git", "case/cad", "lite/src", ".cache/n",
        ] {
            fs::create_dir_all(d.p(&format!("all/{p}"))).unwrap();
        }
        for f in [
            "case/cad/ring.py",
            "lite/src/main.py",
            "notes.md",
            ".cache/n/f",
        ] {
            fs::write(d.p(&format!("all/{f}")), "x").unwrap();
        }
        d
    }

    #[test]
    fn projects_without_git_in_a_folder_of_projects() {
        let d = many();
        let sh = |dir: &'static str, to: &str| {
            let cmd = format!("cd {} && make", d.p(to));
            ("Bash", json!({"command": cmd}), dir, false)
        };
        // Back and forth between two, its own folder sometimes in between.
        let w = d.after(
            "all",
            &[
                sh("all", "all/lite"),
                sh("all/lite", "all/case"),
                sh("all", "all/lite/src"),
                sh("all", "all/case/cad"),
            ],
        );
        assert_eq!(
            (w.folder, w.others),
            (d.p("all/case"), vec![d.p("all/lite")])
        );
        // A file edited there.
        let edit = |p: &str| ("Edit", json!({"file_path": d.p(p)}), "all", false);
        let w = d.after(
            "all",
            &[edit("all/x/.git/../a"), edit("all/case/cad/ring.py")],
        );
        assert_eq!((w.folder, w.others), (d.p("all/case"), vec![d.p("all/x")]));
        assert_eq!(w.files, [d.p("all/case/cad/ring.py")]);
        // Loose and hidden files are in no project.
        let w = d.after("all", &[edit("all/notes.md"), edit("all/.cache/n/f")]);
        assert_eq!(w.folder, d.p("all"));
    }

    #[test]
    fn a_project_that_holds_repositories() {
        let d = many();
        for r in ["r1", "r2", "r3"] {
            fs::create_dir_all(d.p(&format!("all/case/{r}/.git"))).unwrap();
        }
        // Its own files are its own, wherever the session started; its
        // repositories' are theirs.
        for (cwd, file, want) in [
            ("all/case", "all/case/cad/ring.py", "all/case"),
            ("all", "all/case/cad/ring.py", "all/case"),
            ("all/case", "all/case/r1/a.py", "all/case/r1"),
            // Another project than the session's.
            ("all/x", "all/lite/src/main.py", "all/lite"),
        ] {
            let read = ("Read", json!({"file_path": d.p(file)}), cwd, false);
            assert_eq!(d.after(cwd, &[read]).folder, d.p(want), "{cwd}: {file}");
        }
    }
}
