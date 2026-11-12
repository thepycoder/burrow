# Spike: plugin route, 12 Nov 2026

**Question:** can burrow be an opencode plugin today, using two unsupported workarounds?
1. Anchored forks created from a text selection, with highlights painted into the app's timeline.
2. Forks hidden from the session list by archiving them.

**Answer:** yes. Both work in the official OpenCode Desktop 2.2.7 (the `.deb` from opencode.ai) with `@opencode/cli` 2.2.7, using the plugin in `plugin/`. The model was a local OpenAI-compatible mock (`spike/mock/server.mjs`) that logs every request.

## Results

API level (`spike/api-test.mjs`, 20/20):

| Check | Result |
|---|---|
| `fork({ before: <next message> })` copies history through the highlighted answer and leaves out later turns | ✅ |
| Fork records `fork.sessionID` and the boundary; `parentID` stays unset | ✅ |
| `PATCH archived: true` plus `metadata.burrow.anchor` are stored | ✅ |
| **An archived fork still accepts prompts and answers** | ✅ |
| The model sees the parent answer and the quote, but not the later parent turn | ✅ |
| The fork stays archived after prompting, and its metadata survives | ✅ |
| `GET /api/session?archived=false` hides it. The unfiltered list does *not*, so clients must filter. | ✅ |
| Nested fork (a fork of a fork) behaves the same | ✅ |
| Alternative, `create({ parentID })`: hidden natively, but starts with **no** parent history | ✅ (rules it out) |
| Prompt-cache prefix: the system prompt, the parent turn and the tools are byte-identical between parent and fork | ✅ |

Desktop GUI (`spike/e2e/*.mjs`, driven over CDP; 14/15 plus the list and virtualization checks):

| Check | Result |
|---|---|
| A third-party GUI plugin loads from a local directory listed in `plugins` (style, highlight and setup all ran) | ✅ |
| Real mouse-drag selection, then the `Ctrl+Shift+K` command, then the host's prompt dialog | ✅ `04-dialog.png` |
| The fork is created, archived, prompted, and listed in the right-rail `Panel` with its quote, question and answer | ✅ `05-branch-rail.png` |
| The highlight is painted on exactly the selected passage (CSS Custom Highlight API) | ✅ |
| Clicking the highlight focuses its card in the rail | ✅ |
| "Open branch" opens the fork as a full session; the rail shows "↑ Back to parent" | ✅ |
| Nested branch from inside a branch | ✅ `08-nested.png` |
| Back to the parent: the timeline remounts and the highlight is repainted | ✅ `09-back-to-parent.png` |
| Virtualized timeline: the anchored part unmounts at the bottom (0 painted) and is repainted on scrolling back (1 painted) | ✅ `14-after-virtual-scroll.png` |
| The same sentence repeated in later answers is **not** highlighted (anchors are keyed by part id) | ✅ |
| The Home session list and the session search show no branches | ✅ `11-home.png` |
| (The one "fail" was my own sidebar selector catching the rail, not a leak) | — |

## What I learned that changes the design

- **The anchor store comes free.** Sessions have a writable `metadata` object. The anchor lives on the fork itself, so no sidecar store is needed. Listing branches = `session.list({ archived: true, directory })`, filtered by `metadata.burrow.anchor.sessionID`.
- **`data-message-id` in the timeline is the turn's user message**, not the assistant message. The owning message is the prefix of `data-timeline-part-id` (`msg_…:text:0`). Using the wrong one would have forked *before* the answer being asked about. This is exactly the kind of internal detail a host hook would hide.
- **`message.list` caps `limit` at 200**, so finding the fork boundary has to page through results.
- **Third-party GUI plugins load only in Desktop, not in the web UI.** The bundle loader needs the Electron bridge (`platform.plugins`); the server already serves bundles at `GET /api/plugin/gui`. Correction to my earlier note: `opencode web` cannot run this plugin today.
- **Archived also means hidden from session search.** Branches are reachable only through their anchors and the rail.
- **Opening a branch adds a titlebar tab.** That's fine, but the UX should probably reuse one "branch" tab rather than stack them.
- **Desktop quirk:** the background `opencode-cli serve --service` inherits the Electron main process's `--remote-debugging-port` socket, so a relaunch on the same port fails. This only matters for testing.

## Not covered yet

- The agent's navigation tool (a server plugin part): next step.
- Selecting while a response is still streaming, selections that span several parts, and code blocks or diffs (shadow DOM).
- Robustness to upstream DOM changes: everything fragile is in `plugin/src/anchor.ts` (about 120 lines).

## Reproduce

```sh
cd plugin && npm install && npm run build          # builds dist/gui-experimental.cjs
node spike/mock/server.mjs 4010 &                   # mock model
# global opencode.jsonc: see spike/opencode.jsonc (mock provider + "plugins": ["<repo>/plugin"])
opencode serve --port 4096 & node spike/api-test.mjs http://127.0.0.1:4096 <password> <dir>
# Desktop: start with --remote-debugging-port=9333 (see spike/restart-desktop.sh), then:
node spike/e2e/step1.mjs && node spike/e2e/e2e.mjs && node spike/e2e/lists.mjs && node spike/e2e/virtual.mjs
```
