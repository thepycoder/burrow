# Burrow Review — specification

Status: agreed design, 2026-12-03 (grilling session). Experimental: built so it can be dropped without touching the rest of Burrow. Referenced from `SPEC.md` D18.

## 1. What it is

A second kind of Burrow window for **reading a code change with an agent at your side**. You open a diff (your uncommitted changes, a branch, or a colleague's Bitbucket/GitHub PR), the agent first digests it and gives you a guided tour, and then you select lines anywhere in the repo and ask about them. Every question becomes a normal Burrow branch, so the answers live in the chat window, which sits next to the review window and works with it.

It is **read-only**: review, get help, get things explained, find the reasons behind decisions. It is not an agentic coding tool. Anything that needs changing goes into the final export, and from there into a normal chat thread.

### Goals

- Review colleagues' PRs (main use; Bitbucket at work) and agent output, always as a git diff in the context of the whole repo.
- A digest on opening: what the change is for, the approach, which files to read in which order. That answer is the index you branch your questions from.
- Comments anchored to lines; questions answered by an agent; your own notes collected into a markdown review you finish yourself.
- The review window and the chat window work together; nothing from the chat window is rebuilt in the review window.
- The worktree is a normal checkout where the PR shows as uncommitted changes, so any editor (local or over SSH) can look at it.

### Non-goals (v1)

- Code edits by the agent in the reviewed code, suggestions, commits, pushing to the PR branch.
- Any Bitbucket/GitHub API: no PR list, no reading or posting PR comments. Git only.
- Side-by-side diff, auto-fetch of new commits.
- An agent first pass that writes its own comment cards (the digest comes first; agent comments are the obvious next step, §10).
- A "review this thread's changes" action in the chat window.

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| R1 | **Read-only purpose.** The review window is for understanding a change. Fixes go through the export into a normal chat thread. | Keeps scope small; implementation work already has a home (chat). |
| R2 | **Sources: git only.** Uncommitted changes in a repo; a source branch against a target branch (diffed from the merge-base, like the PR page); or a pasted PR URL parsed into those branches. Nothing is posted back. | An exact PR diff without auth or API work. The final review is written by the user. |
| R3 | **Code placement**: modules inside the existing crates behind a `review` cargo feature, logically separate and loosely coupled. Protocol additions are one wrapped variant, `Review(…)`. Reviews and comments live in their own `review.db`. | The experiment can be removed cleanly; Burrow's schema stays untouched. |
| R4 | **Window**: `burrow-ui --review [<repo>]`, plus a "New review window" tray entry. Another process on the same daemon (D16). The daemon runs all git. | Matches one-process-per-window; git runs where the repo and the agents are. |
| R5 | **Worktree as uncommitted changes.** For branch/PR sources the daemon makes a worktree at the PR head, then `git reset --mixed <merge-base>`: files are the PR, git sees the whole PR as uncommitted changes. Refresh repeats this against the new head. Uncommitted-changes reviews use the repo dir directly, with no worktree. | Your own checkout is never touched; any editor's git view shows exactly the PR diff. |
| R6 | **Agent sandbox: protect the PR, allow scratch.** Review agents may run commands and write freely in `reviews/<id>/scratch`. Worktree edits are denied where the backend can express it, and the instructions say so. The daemon checks the worktree against the head commit's tree and flags any difference (Show / Discard); Refresh is blocked until it is resolved. | Strict read-only modes stop agents from proving things with throwaway scripts, mocks or benchmarks. The integrity check catches what per-backend rules can't (shell writes, your own edits). |
| R7 | **Thread layout**: one root thread per review (cwd = the worktree, see §5.3 for Codex); its first turn is the **digest**, ending in a fenced `burrow-tour` block the review window parses. Each Ask is a branch off the root. | Uses Burrow's branch tree as intended; the digest is the index answer. |
| R8 | **Two comment kinds**: **Ask** (goes to the agent as a branch) and **Note** (yours, goes only to the export). A Note can become an Ask. | Notes are what your review is made of; Asks are how you get there. |
| R9 | **Drafts plus send now.** Asks are drafts by default; Submit sends all drafts as parallel branches; any Ask can be sent on its own right away. | Batching fits how a diff is read; a single quick question stays quick. |
| R10 | **Cards, not chat**: a card shows the comment, its status and a one-line answer summary. Clicking it opens the thread in the chat window. | The conversation already has a full UI; don't build a second one. |
| R11 | **Generic UI intents** relayed by the daemon: `FocusThread` and `Reveal`. The chat window turns `path:line` in answers into `Reveal` links. | Ties the two windows together both ways without the chat code depending on review code. `Reveal` is useful on its own too. |
| R12 | **Whole repo, not just the diff**: changed-file tree, fuzzy open of any file, comments on any line. Viewed marks and outdated comments as in Bitbucket/GitHub. | "You forgot this other caller" is a common review comment. |
| R13 | **Unified diff** with `syntect` highlighting, expandable context, line/range/text selection, keyboard first, before-only and after-only views. | Side-by-side is mostly layout work in Rune; deferred. |
| R14 | **Open in editor, local or remote**, from client-side config templates. | The editor runs where the window runs; the worktree lives where burrowd runs. |
| R15 | **Export**: PR summary, Notes, Asks with answer summaries. Copy, save as `.md`, or start a chat thread with it. | The final review is the real output; the chat thread is the way into implementation. |
| R16 | **Archive** removes the worktree and keeps everything else; reopening recreates the worktree at the recorded head. | Cheap to keep; "why did we accept this" comes up later. |

## 3. Flow

1. **New review** (review window picker):
   - **Repo**: one of the cwds the daemon knows, or a path.
   - **Source**: uncommitted changes · branch vs target (defaults: current branch vs the remote's default branch) · PR URL (Bitbucket Cloud/Data Center and GitHub URL shapes parsed into source/target branch where the URL carries them; otherwise ask for the target).
   - **Context**: optional free text: paste the PR title and description, a ticket, anything.
   - **Agent**: backend + model + effort, defaulting to the last ones used for a review (R7 branches inherit them, and they can be changed per thread in chat as usual).
2. The daemon fetches, creates the worktree (R5) and the scratch dir, creates the root thread and starts the **digest** turn (§6.1).
3. The review window shows the file tree (in tour order once the digest arrives), the diff, and the tour notes. The chat window shows the root thread like any other thread; you can branch from the digest there as usual.
4. You read, select lines, write **Asks** and **Notes**. Submit sends the drafted Asks; answers come back as card summaries; clicking a card opens the thread in chat, where you continue the conversation.
5. **Refresh** when the PR moves: fetch, re-run R5 against the new head, re-mark viewed files and outdated comments.
6. **Export** (R15), then **Archive** (R16).

## 4. Data model (`review.db`)

Separate SQLite file next to `burrow.db`, opened only by the review module. Threads stay in `burrow.db` like every other thread; `review.db` only refers to their ids.

```
review
  id, title, repo_path,
  source_kind      -- 'uncommitted' | 'branches' | 'pr_url'
  source_ref, target_ref, pr_url?,
  remote,           -- remote the refs came from
  head_sha, merge_base_sha,   -- as of the last refresh
  worktree_path?,   -- null for 'uncommitted' and when archived
  scratch_path,
  context_text,     -- the pasted PR description etc.
  root_thread_id,
  tour_json?,       -- parsed burrow-tour block, see §6.1
  state             -- 'active' | 'archived'
  created_at, updated_at

review_file_view    -- R12 "viewed"
  review_id, path, blob_sha   -- viewed while the file had this content

review_comment
  id, review_id,
  kind             -- 'ask' | 'note'
  path, side       -- 'old' | 'new' (which side of the diff the lines are on)
  line_start, line_end,       -- on that side, at anchor_sha
  anchor_sha,      -- head (or merge-base for 'old') when written
  quote,           -- the selected text / lines, for re-anchoring and display
  body,
  state            -- 'draft' | 'sent' | 'answered' | 'outdated'
  thread_id?,      -- the Ask's branch, once sent
  summary?,        -- one-line answer summary (§6.3)
  created_at, updated_at
```

`outdated` is set on Refresh when the anchored lines changed between `anchor_sha` and the new head. The comment stays visible with its original quote. "Answered" is derived from the branch's turn ending and stored so the window doesn't have to read transcripts.

## 5. Daemon

### 5.1 Module layout (R3)

- `burrow-protocol`: a `review` module with `ReviewClientMsg` / `ReviewServerMsg`; `ClientMsg::Review(ReviewClientMsg)` and `ServerMsg::Review(ReviewServerMsg)` behind the `review` feature. The UI intents (§7) are **not** in this module; they're general protocol.
- `burrowd`: a `review/` module (store, git, worktree, integrity check, prompts, export). Core gets one routing line for `ClientMsg::Review`, and a small hook so the review module hears "turn ended on thread X" from the existing broadcast bus (no new coupling: it subscribes like a client).
- `burrow-ui`: a `review/` module with its own root view; `main.rs` picks it with `--review`.

### 5.2 Git

All git runs in the daemon, with the system `git` binary (as with `claude`, `ssh`: no library).

- **Fetch**: `git fetch <remote> <source> <target>`.
- **Worktree** (R5): `git worktree add --detach <reviews>/<id>/worktree <head_sha>`, then `git -C <wt> reset --mixed <merge_base_sha>`. New files in the PR show as untracked; mark them with `git add -N` (intent to add) so editors and `git diff` show them as added.
- **Diff for the window**: `git diff <merge_base_sha> <head_sha>` (never the working tree, so scratch edits or stray writes can't leak in) with `--find-renames`. File content at either side via `git show <sha>:<path>`.
- **Uncommitted source**: diff `HEAD` against the working tree in the repo itself; "head" is the working tree. No integrity check (it's your own working copy and the content is expected to change); Refresh just re-reads.
- **Integrity check** (R6): `git -C <wt> diff --stat <head_sha>` plus untracked files not in the PR. Non-empty → `ReviewServerMsg::Dirty { files }`. **Discard** = `git -C <wt> checkout <head_sha> -- . && git clean -fd` (then the reset of R5 again). Run after each review-thread turn ends, on Refresh, and on window open.
- **Refresh**: blocked while dirty; otherwise fetch, recompute merge-base, recreate the R5 state at the new head, mark `outdated` comments, clear `review_file_view` rows whose `blob_sha` no longer matches.
- **Archive**: `git worktree remove --force`, keep `scratch/` (it may hold something the agent made to explain a point) until the review is deleted.

### 5.3 Agent sandbox per backend (R6)

The thread's instructions (root primer, §6.1) always state: the reviewed code is read-only; write scratch files only in `<scratch>`; running tests and scripts is fine. On top of that, per backend, **to verify when implementing**:

- **Claude Code**: keep the user's permission mode, add deny rules for writes in the worktree, e.g. `--disallowedTools "Edit(<wt>/**)" "Write(<wt>/**)" "NotebookEdit(<wt>/**)"` (path-scoped permission rules). Pass `--add-dir <scratch>`. Bash writes are not covered; the integrity check is the backstop.
- **Codex**: `workspace-write` makes the cwd writable, so run the review threads with **cwd = scratch** and the worktree only readable (the primer names the worktree path; `read-only` everywhere else). If Codex can't read outside its cwd in that mode, fall back to cwd = worktree and rely on the integrity check.
- **Copilot**: check whether `--deny-tool` takes path patterns. If not, instructions + integrity check only.

These settings are fixed on review threads: the chat window shows them but changing the permission mode there doesn't lift the worktree deny rules.

### 5.4 Messages (sketch)

```
ReviewClientMsg
  List                               -> Reviews
  Create { repo, source, context, agent }
  Open { id } / Close { id }         -- subscribe to one review's updates
  Refresh { id }
  Diff { id }                        -> DiffSummary (files, stats, tour order)
  File { id, path, side }            -> full file text at merge-base / head
  FindFile { id, query }             -> paths (fuzzy)
  Comment { id, draft }              -- create / edit; Delete { id, comment }
  Send { id, comments: Vec<id> }     -- Submit = all drafts
  MarkViewed { id, path, viewed }
  Discard { id }                     -- integrity: reset worktree to the PR
  Export { id, target: Markdown | File(path) | NewThread { cwd } }
  Archive { id } / Reopen { id }

ReviewServerMsg
  Reviews, Review (full state), DiffSummary, FileText, Paths,
  CommentChanged, Dirty { files }, ExportDone, Error
```

## 6. Agent side

### 6.1 Root thread and digest

The root thread starts with a primer (one user message, built by the daemon):

- what this is (a read-only code review; you're helping the user understand it),
- the sandbox rules (§5.3) with the worktree and scratch paths,
- source and target branch, merge-base and head SHAs, `git log --oneline merge-base..head`,
- the changed files with stats (the full diff is not pasted; the agent reads it with `git diff` or by opening files),
- the user's context text,
- the digest request:
  1. What problem does this solve / what feature does it add?
  2. The approach in short.
  3. Things that stand out (risks, surprises, decisions worth asking about).
  4. A reading order, ending with exactly one fenced block:

````
```burrow-tour
[
  {"path": "src/foo.rs", "note": "Start here: the new entry point."},
  {"path": "src/bar.rs", "note": "Called by foo; the core change."}
]
```
````

The review window parses the **last** `burrow-tour` block of the root's latest digest turn (so asking the root to redo the tour works). Unparseable → keep the plain changed-file order and show a small "no tour" hint. Files the tour leaves out go below it, in plain order.

### 6.2 Ask branches

An Ask is a checkpoint branch (D13) off the end of the root's digest turn, so it carries the digest and primer as context. Its first message:

- the file, side and line range,
- the selected lines, plus the surrounding hunk (or ±20 lines when the comment is outside the diff),
- the user's question,
- "Start your answer with a one-line TL;DR."

Sending several Asks at once starts several branches in parallel. Branches from branches, bring-back etc. are all the normal chat features, in the chat window.

### 6.3 Summary for cards

The card summary is the first line of the branch's latest assistant reply (the TL;DR), cut to ~120 chars. No extra model call.

## 7. Linking the windows (R11)

Two general messages, outside the `review` feature:

```
ClientMsg::Intent(UiIntent)   ->   broadcast ServerMsg::Intent(UiIntent)
UiIntent::FocusThread { thread_id }
UiIntent::Reveal { repo: String, path: String, line: Option<u32> }
```

- Every window reports focus changes (`ClientMsg::WindowFocused`), so the daemon knows the most recently focused window of each kind and sends the intent to that one only.
- **FocusThread** → that chat window opens the thread. No chat window open → the daemon starts one (as the tray does).
- **Reveal** → the most recently focused review window whose review matches `repo` (repo path or worktree path) jumps to the file and line. None → a new review window opens on the active review for that repo, or the picker with the repo preselected.
- **Chat window**: in assistant messages, `path:line` / `path:line-line` / `path` (relative to the thread's cwd, or absolute) that exist on the daemon's side become links sending `Reveal`. That's the only change to the chat UI.

## 8. Review window (UI)

### 8.1 Layout

- **Left**: review header (title, source, head, Refresh, Open in editor, Export, dirty warning) · file tree (tour order, viewed checkmarks, comment counts) · comment list.
- **Centre**: the file: diff, before-only or after-only (§8.2), with comment cards inline under their lines and the tour note above the file.
- No composer, no transcript: thread content is in the chat window.

### 8.2 Diff view (R13)

- Unified diff, `syntect` highlighting, collapsed context with "show more" in both directions, up to the whole file.
- **Before only** / **after only**: the whole file at merge-base or head, with changed lines highlighted. Comments show on the side they belong to.
- Files outside the diff open as plain highlighted files (after side), commentable.
- Renames shown as `old → new`; binary and very large files as a stub with "open in editor".

### 8.3 Selection and comments

- Click a line number to start a comment on that line; shift-click to extend to a range; or select text, which anchors to the lines it covers and becomes the comment's quote.
- Works on added, removed and context lines, and on files outside the diff.
- The comment box: Ask / Note toggle, body, Save draft · Send now.
- Cards: kind, body, state (draft · thinking · answered · outdated), TL;DR summary. Click → `FocusThread`. Card menu: edit, delete, turn a Note into an Ask.

### 8.4 Keys

| Key | Action |
|---|---|
| `n` / `p` | next / previous file |
| `]` / `[` | next / previous comment |
| `v` | toggle viewed on the current file |
| `c` | comment on the selection |
| `1` / `2` / `3` | before only / after only / unified diff |
| `Ctrl+Enter` | Submit all drafts |
| `Ctrl+P` | open any file (fuzzy) |
| `e` | open the current file and line in the editor |

## 9. Editor and export

### 9.1 Open in editor (R14)

Client-side config (`config.toml` of burrow-ui), since the editor runs where the window runs:

```toml
[review.editor]
local  = "code --goto {path}:{line}"
remote = "zed ssh://{ssh_host}{path}:{line}"
# remote = "code --remote ssh-remote+{ssh_host} --goto {path}:{line}"
```

- The daemon always sends absolute paths on its own machine.
- `remote` is used when the window talks to a daemon on another machine: `--remote <host>` (D17), where `{ssh_host}` is that host as given (so ssh aliases work); otherwise a non-loopback `--addr`, where `{ssh_host}` is the address's host and can be overridden with `ssh_host = "user@host"`.
- `{line}` is dropped together with its leading `:` when there's no line.
- Available on the review header (worktree root), on each file (current line), and on a card (its line).

### 9.2 Export (R15)

Markdown, built by the daemon:

```markdown
# Review: <title> (<source> → <target>, <short head sha>)

## Summary
<sections 1–2 of the digest>

## Notes
- `src/foo.rs:42-47` — <note>
  > <quoted lines>

## Questions asked
- `src/bar.rs:10` — <question> → <TL;DR> (thread: <thread title>)
```

Targets: copy to clipboard (client side) · save as `.md` (path on the daemon's machine, default `<scratch>/../review.md`) · **new chat thread** with the export as its first message, cwd = the review's repo path (not the worktree), using the default backend, then `FocusThread` on it.

## 10. Later

- Agent first pass: agent-written cards (possible bugs, unclear spots) you keep or dismiss, in the same card loop.
- Read-only PR list from the Bitbucket API (Cloud vs Data Center to settle then).
- Side-by-side diff.
- "Review this thread's changes" from the chat window (agent output reviews), possibly with D1's worktrees.
- Diff of what changed since your last visit ("changes since last review").

## 11. Milestones

1. **R-M1 — Daemon**: `review.db`, git/worktree/integrity, `Create`/`Diff`/`File`/`Refresh`/`Archive`, root thread with primer and digest, tour parsing. Tested with fixture repos (create, refresh after a new commit, dirty detection, discard).
2. **R-M2 — Review window**: picker, file tree in tour order, unified diff with highlighting, before/after views, keys, viewed marks.
3. **R-M3 — Comments**: Ask/Note, drafts, Submit, branch creation, cards with TL;DR, outdated on Refresh.
4. **R-M4 — Linking**: `UiIntent` (FocusThread, Reveal), window focus tracking, path links in the chat window.
5. **R-M5 — Editor and export**: editor templates (local/remote), markdown export, new-thread export.

## 12. Implementation notes

Status: R-M1 to R-M5 are built (behind the `review` cargo feature, on by default in `burrowd`, `burrow-protocol` and `burrow-ui`).

- **Daemon**: `crates/burrowd/src/review/` (`git.rs`, `diff.rs`, `store.rs`, `prompts.rs`, `mod.rs`); tests in `crates/burrowd/tests/review.rs` (fixture repos, fake agent).
- **Window**: `burrow-ui --review [<repo>]` (the daemon starts it this way for a `Reveal` with no review window, and the tray has "New review window"). State and logic in `crates/burrow-ui/src/review/`, views in `src/ui/review.rs`, headless tests in `tests/review.rs`, screenshots with `--scene demo-review` / `demo-review-picker`.
- **Diff view**: rune-kit's `DiffView` (its syntax highlighting, not `syntect`). The file first shows from the summary's hunks, then from both whole texts, which makes unchanged ranges expandable.
- **Before / after only**: the whole file at that side. rune-kit can't tint unchanged rows, so the changed lines are listed as chips above the file (click to scroll) rather than highlighted in place.
- **Selection**: line numbers (click, shift-click, drag) or the hovered line's `+`. The quote is the selected lines' text, not a sub-line text selection.
- **Send now**: `CommentDraft.send` saves and branches an Ask in one request.
- **Editor config**: `~/.config/burrow-ui/config.toml` (`[review.editor]` with `local`, `remote`, `ssh_host`). Templates are split into arguments before the placeholders are filled; no shell.
- **Path links**: the chat window rewrites `path:line` references in replies (in code spans, or bare with a line number) into `burrow-reveal:` links; highlight offsets are remapped.
