# burrow (working name)

A desktop interface for opencode where you drill into a response by selecting text and asking about it.

## Idea

- Start a normal opencode thread for one purpose, e.g. "review this PR, give me the main aspects".
- Select any passage of an assistant response and ask a question about it. That starts a **fork** of the thread, focused on the selected text.
- Forks never show up in the session sidebar. Each fork stays anchored to its highlight in the parent message, and is also listed in a branch rail on the right, as in Rabbithole.
- Forks nest: you can select text inside a fork and fork again. You move up and down this tree of questions.
- The agent gets a tool to read the tree, so work done in one branch can be referenced from another.
- No canvas view for now.

## Known facts (opencode `main`, 12 Nov 2026)

- `POST /api/session/{id}/fork` takes `before: messageID`. With it, messages strictly before that message are copied; without it, the full history is copied.
- A fork gets `parent_id: null` and `fork_session_id = <source>`. The app's root session list filters on `parentID` only, so forks currently **do** appear in the sidebar.
- The desktop/web app (`packages/app`, SolidJS + Electron) already has a selection toolbar on the session timeline that attaches `quote` parts to the composer.
- GUI plugin SDK (`@opencode/plugin/gui`): side-region `Panel`s, `Command`s, `Slot`s, `ComposerPill`s. There is no registry yet for timeline selection actions, inline text decorations or session-list filtering.
- Server plugins can define tools (`packages/plugin/src/promise/tool.ts`).

## Plugin route (as of 12 Nov 2026)

Supported by the SDK today: a right-rail `Panel`, commands and keybinds, the server client (`ServerRef.client`, fork included), opening a fork as a tab, a server plugin that adds the agent tool and storage, and shipping as one npm package.

Not supported:
- **The timeline.** The SDK has a "No timeline work" rule: the only timeline surfaces are `session.header` and fenced code blocks. So there is no selection-toolbar action and no inline highlight.
- **The sidebar.** Forks are root sessions, and there is no hook to filter the list.
- **Rendering a branch in the rail.** The host's timeline renderer is not exposed; render with `ctx.ui.Markdown`, or open the fork as a tab.

Workarounds (unsupported, both confirmed working in Desktop 2.2.7, see [SPIKE.md](SPIKE.md)):
- Bundles are evaluated with `new Function` in the window realm, so the plugin has full DOM access. A keybind command reads `window.getSelection()` and maps it through `data-timeline-part-id`, whose prefix is the owning message. (`data-message-id` is the turn's user message.) Highlights use the CSS Custom Highlight API and are re-applied when the virtualized timeline mounts parts.
- Archive the fork right after creating it. The session list and search skip archived sessions, and an archived fork still answers prompts. The anchor lives in the fork's own `metadata`.

GUI plugins load only in Desktop: the web UI has no plugin bridge.

The upstream fix would be generic `SelectionAction` and text-mark registries, plus a child option on fork. The host already has exact-offset quote anchoring (`captureQuoteSource` in `packages/app/src/session/timeline/quote-highlight.ts`).

## Open decisions

1. Which base to build on: a new client on the Rabbithole fork, a fork of opencode's `packages/app`, or a GUI plugin plus an upstream PR for the missing hooks.
2. What context a fork gets: the full copied transcript, or a packed context built the way Rabbithole does it.
3. ~~Where the branch tree is stored~~: settled by the spike. It lives in each fork's session `metadata`, which both the UI and a server-side tool can read.

## Layout

- `plugin/`: the opencode plugin (`./gui-experimental` bundle). `src/anchor.ts` holds every DOM workaround.
- `spike/`: mock model, API test, desktop end-to-end scripts, results and screenshots.
