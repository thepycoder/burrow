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

## Open decisions

1. Which base to build on: a new client on the Rabbithole fork, a fork of opencode's `packages/app`, or a GUI plugin plus an upstream PR for the missing hooks.
2. What context a fork gets: the full copied transcript, or a packed context built the way Rabbithole does it.
3. Where the branch tree is stored: in the client, or in a server plugin that serves both the UI and the agent's tool.
