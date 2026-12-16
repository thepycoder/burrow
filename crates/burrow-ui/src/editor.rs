//! Open in editor (SPEC §6.8c): the folder a thread's agent works in, or
//! one of its files at a line, in the user's code editor. The editor runs
//! where the window runs, so which one is this computer's choice, kept in
//! `~/.config/burrow-ui/editor` and not with the daemon's settings. In a
//! window on a remote host, editors that can open folders over SSH do.
// The web build has no editor to start: most of this goes unused there.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

use std::path::{Path, PathBuf};
use std::rc::Rc;

use burrow_protocol::Workspace;
use rune::{Chord, ChordKey, ChordMod, KeyEvent, Tx};

use crate::State;

/// Opens the focused thread's folder (Ctrl+Shift+E).
pub const SHORTCUT: Chord = Chord::new(ChordKey::Char('e'))
    .with(ChordMod::Primary)
    .with(ChordMod::Shift);

/// How an editor is told what to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    /// VS Code and the editors made from it.
    Code,
    Zed,
    Kate,
    Sublime,
    /// Runs in a terminal window: `nvim +12 file`.
    Vim,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Editor {
    /// What the choice is stored as.
    pub id: &'static str,
    pub name: &'static str,
    /// Its command; names differ between distributions.
    bins: &'static [&'static str],
    style: Style,
}

/// The editors looked for, the default first: the first one installed.
pub const EDITORS: &[Editor] = &[
    Editor {
        id: "vscode",
        name: "VS Code",
        bins: &["code", "code-oss"],
        style: Style::Code,
    },
    Editor {
        id: "cursor",
        name: "Cursor",
        bins: &["cursor"],
        style: Style::Code,
    },
    Editor {
        id: "vscodium",
        name: "VSCodium",
        bins: &["codium", "vscodium"],
        style: Style::Code,
    },
    Editor {
        id: "windsurf",
        name: "Windsurf",
        bins: &["windsurf"],
        style: Style::Code,
    },
    Editor {
        id: "zed",
        name: "Zed",
        bins: &["zeditor", "zedit", "zed"],
        style: Style::Zed,
    },
    Editor {
        id: "sublime",
        name: "Sublime Text",
        bins: &["subl"],
        style: Style::Sublime,
    },
    Editor {
        id: "kate",
        name: "Kate",
        bins: &["kate"],
        style: Style::Kate,
    },
    Editor {
        id: "nvim",
        name: "Neovim",
        bins: &["nvim"],
        style: Style::Vim,
    },
];

/// Terminals a [`Style::Vim`] editor opens in, with what goes before the
/// command to run.
const TERMINALS: &[(&str, &[&str])] = &[
    ("xdg-terminal-exec", &[]),
    ("konsole", &["-e"]),
    ("ghostty", &["-e"]),
    ("kitty", &[]),
    ("alacritty", &["-e"]),
    ("foot", &[]),
    ("wezterm", &["start", "--"]),
    ("gnome-terminal", &["--"]),
    ("xterm", &["-e"]),
];

/// A program to start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launch {
    pub argv: Vec<String>,
    /// The folder to start it in.
    pub dir: Option<String>,
}

type Run = Rc<dyn Fn(&Launch) -> Result<(), String>>;

/// The editors on this computer and the one in use.
#[derive(Clone)]
pub struct Editors {
    /// Those installed, in [`EDITORS`]' order, with the command found.
    pub found: Vec<(&'static Editor, String)>,
    /// The terminal for editors that need one, and what goes before the
    /// command in it.
    terminal: Option<Vec<String>>,
    /// The chosen one's id (it may have been uninstalled since).
    chosen: Option<String>,
    /// Starts a program (tests put their own here).
    pub run: Run,
}

impl Default for Editors {
    /// None known yet: what a window shows before [`Editors::detect`].
    fn default() -> Self {
        Editors {
            found: Vec::new(),
            terminal: None,
            chosen: None,
            run: Rc::new(spawn),
        }
    }
}

impl Editors {
    /// Looks on PATH, and reads the stored choice.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn detect() -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        let on_path = |bin: &str| dirs.iter().any(|d| d.join(bin).is_file());
        let chosen = choice_file()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map(|s| s.trim().to_string());
        Self::with(&on_path, chosen.as_deref())
    }

    /// The editors `on_path` has, with `chosen` picked.
    pub fn with(on_path: &dyn Fn(&str) -> bool, chosen: Option<&str>) -> Self {
        let terminal = TERMINALS.iter().find(|(t, _)| on_path(t)).map(|(t, pre)| {
            std::iter::once(t)
                .chain(pre.iter())
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        });
        Editors {
            found: EDITORS
                .iter()
                .filter(|e| e.style != Style::Vim || terminal.is_some())
                .filter_map(|e| Some((e, e.bins.iter().find(|b| on_path(b))?.to_string())))
                .collect(),
            terminal,
            chosen: chosen.map(str::to_string),
            ..Default::default()
        }
    }

    /// The editor in use: the chosen one, else the first installed.
    pub fn current(&self) -> Option<&(&'static Editor, String)> {
        self.found
            .iter()
            .find(|(e, _)| Some(e.id) == self.chosen.as_deref())
            .or_else(|| self.found.first())
    }

    /// The command that opens `file` (with a line) in `folder`'s window, or
    /// just the folder. `ssh`: both are on that host.
    pub fn command(
        &self,
        folder: &str,
        file: Option<(&str, Option<u32>)>,
        ssh: Option<&str>,
    ) -> Result<Launch, String> {
        let Some((editor, bin)) = self.current() else {
            return Err("No code editor found on this computer (Burrow looks for VS Code, Cursor, VSCodium, Windsurf, Zed, Sublime Text, Kate and Neovim on PATH).".into());
        };
        let at = |(path, line): (&str, Option<u32>)| match line {
            Some(n) => format!("{path}:{n}"),
            None => path.to_string(),
        };
        let mut argv = vec![bin.clone()];
        let mut dir = Some(folder.to_string());
        match (editor.style, ssh) {
            (Style::Code, None) => {
                argv.push(folder.into());
                match file {
                    Some((path, None)) => argv.push(path.into()),
                    Some(f) => argv.extend(["--goto".into(), at(f)]),
                    None => {}
                }
            }
            // It can't look at the host to tell a folder from a file: the
            // slash says so, and `--goto` that the other one is a file.
            (Style::Code, Some(host)) => {
                argv.extend(["--remote".into(), format!("ssh-remote+{host}")]);
                argv.push(format!("{}/", folder.trim_end_matches('/')));
                if let Some(f) = file {
                    argv.extend(["--goto".into(), at(f)]);
                }
                dir = None;
            }
            (Style::Zed, Some(host)) => {
                let path = file.map_or(folder, |(p, _)| p);
                argv.push(format!("ssh://{host}{}", url_path(path)));
                dir = None;
            }
            (_, Some(host)) => {
                return Err(format!(
                    "{} can't open folders on {host}. Pick VS Code, Cursor or Zed in Settings.",
                    editor.name
                ));
            }
            (Style::Zed | Style::Sublime, None) => {
                argv.push(folder.into());
                argv.extend(file.map(at));
            }
            (Style::Kate, None) => match file {
                Some((path, line)) => {
                    if let Some(n) = line {
                        argv.extend(["--line".into(), n.to_string()]);
                    }
                    argv.push(path.into());
                }
                None => argv.push(folder.into()),
            },
            (Style::Vim, None) => {
                let mut t = self.terminal.clone().unwrap_or_default();
                t.append(&mut argv);
                argv = t;
                match file {
                    Some((path, line)) => {
                        argv.extend(line.map(|n| format!("+{n}")));
                        argv.push(path.into());
                    }
                    None => argv.push(folder.into()),
                }
            }
        }
        Ok(Launch { argv, dir })
    }
}

/// `path` for a URL: the bytes that can't stand for themselves escaped.
fn url_path(path: &str) -> String {
    path.bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || b"/-_.~+@,".contains(&b) => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(not(target_arch = "wasm32"))]
fn choice_file() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("burrow-ui").join("editor"))
}

/// Starts `l` on its own: it outlives the window.
#[cfg(not(target_arch = "wasm32"))]
pub fn spawn(l: &Launch) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let (prog, args) = l.argv.split_first().ok_or("nothing to start")?;
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(d) = &l.dir {
        cmd.current_dir(d);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
    // Reaped off the UI thread: some wait for the app they start.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(target_arch = "wasm32")]
pub fn spawn(_: &Launch) -> Result<(), String> {
    Err("that needs the desktop app".into())
}

/// Files a code editor has no use for: they open in their default app.
pub fn is_document(path: &Path) -> bool {
    const EXTS: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "tiff", "ico", "avif", "heic", "pdf", "doc",
        "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "mp3", "wav", "ogg", "opus",
        "flac", "m4a", "mp4", "mkv", "webm", "mov", "avi", "zip", "gz", "xz", "zst", "bz2", "7z",
        "tar", "rar",
    ];
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

/// The last part of a path, for labels.
pub fn name_of(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

impl State {
    /// Where `thread`'s agent works; its own folder until the daemon says.
    pub fn workspace(&self, thread: &str) -> Option<Workspace> {
        let t = self.model.thread(thread)?;
        Some(t.workspace.clone().unwrap_or_else(|| Workspace {
            folder: t.cwd.clone(),
            ..Default::default()
        }))
    }

    /// Opens `folder`, or where `thread`'s agent works now.
    pub fn open_folder(&mut self, thread: &str, folder: Option<String>) {
        let Some(folder) = folder.or_else(|| Some(self.workspace(thread)?.folder)) else {
            return;
        };
        self.launch_editor(&folder, None);
    }

    /// Opens `path` (absolute, on the daemon's machine) in the window of
    /// the folder `thread`'s agent works in.
    pub fn open_file(&mut self, thread: Option<&str>, path: &str, line: Option<u32>) {
        let folder = thread
            .and_then(|t| self.workspace(t))
            .map(|w| w.folder)
            .or_else(|| Some(Path::new(path).parent()?.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "/".into());
        self.launch_editor(&folder, Some((path, line)));
    }

    fn launch_editor(&mut self, folder: &str, file: Option<(&str, Option<u32>)>) {
        let ssh = self.remote.as_ref().map(|r| r.host.as_str());
        if ssh.is_none() && !Path::new(folder).is_dir() {
            self.error = Some(format!("{folder} isn't there (any more)."));
            return;
        }
        let done = self
            .editors
            .command(folder, file, ssh)
            .and_then(|l| (self.editors.run)(&l).map_err(|e| format!("Couldn't open {e}")));
        if let Err(e) = done {
            self.error = Some(e);
        }
    }

    /// Uses the editor `id` on this computer from now on.
    pub fn choose_editor(&mut self, id: &str) {
        self.editors.chosen = Some(id.to_string());
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(f) = choice_file() {
            let stored = f
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&f, format!("{id}\n")));
            if let Err(e) = stored {
                self.error = Some(format!("Couldn't save the choice of editor: {e}"));
            }
        }
    }
}

/// [`SHORTCUT`], for the window's `on_key` and the root's key preview.
pub(crate) fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !SHORTCUT.matches(ev) {
        return false;
    }
    let shown = s.new_root.is_none() && s.opening.is_none();
    let Some(id) = s.focused().filter(|_| shown).map(str::to_string) else {
        return false;
    };
    if !tx.key_repeat() {
        s.open_folder(&id, None);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(
        id: &str,
        file: Option<(&str, Option<u32>)>,
        ssh: Option<&str>,
    ) -> Result<String, String> {
        let on_path = |b: &str| ["code", "zeditor", "kate", "nvim", "konsole"].contains(&b);
        Editors::with(&on_path, Some(id))
            .command("/w/p", file, ssh)
            .map(|l| l.argv.join(" "))
    }

    #[test]
    fn each_editors_command() {
        let f = Some(("/w/p/a.rs", Some(12)));
        let whole = Some(("/w/p/a.rs", None));
        for (id, file, want) in [
            ("vscode", None, "code /w/p"),
            ("vscode", f, "code /w/p --goto /w/p/a.rs:12"),
            ("vscode", whole, "code /w/p /w/p/a.rs"),
            ("zed", f, "zeditor /w/p /w/p/a.rs:12"),
            ("kate", None, "kate /w/p"),
            ("kate", f, "kate --line 12 /w/p/a.rs"),
            ("nvim", f, "konsole -e nvim +12 /w/p/a.rs"),
            ("nvim", None, "konsole -e nvim /w/p"),
        ] {
            assert_eq!(argv(id, file, None).as_deref(), Ok(want));
        }
    }

    #[test]
    fn over_ssh() {
        assert_eq!(
            argv("vscode", Some(("/w/p/Makefile", Some(3))), Some("me@box")).as_deref(),
            Ok("code --remote ssh-remote+me@box /w/p/ --goto /w/p/Makefile:3")
        );
        assert_eq!(
            argv("zed", Some(("/w/p/a b.rs", Some(3))), Some("box")).as_deref(),
            Ok("zeditor ssh://box/w/p/a%20b.rs")
        );
        assert!(argv("kate", None, Some("box")).is_err());
    }

    #[test]
    fn the_editor_in_use() {
        let id = |e: &Editors| e.current().map(|(e, _)| e.id);
        let both = |b: &str| ["kate", "cursor", "nvim"].contains(&b);
        assert_eq!(id(&Editors::with(&both, Some("kate"))), Some("kate"));
        // Not chosen, or gone since: the first one installed.
        assert_eq!(id(&Editors::with(&both, None)), Some("cursor"));
        assert_eq!(id(&Editors::with(&both, Some("zed"))), Some("cursor"));
        // Without a terminal there is no Neovim to offer.
        assert_eq!(Editors::with(&both, None).found.len(), 2);
        let none = Editors::with(&|_| false, None);
        assert!(id(&none).is_none() && none.command("/w", None, None).is_err());
    }

    #[test]
    fn documents_stay_with_their_app() {
        assert!(is_document(Path::new("/a/shot.PNG")));
        assert!(!is_document(Path::new("/a/.env")));
        assert!(!is_document(Path::new("/a/page.html")));
    }
}
