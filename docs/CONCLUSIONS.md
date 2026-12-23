# Branches that stay on their passage, and conclusions that go back up

Agreed 2026-12-23 in a grilling session; replaces Bring back (SPEC §6.8). Three parts: a branch knows what it is for, the user marks the branches that matter for the thread above, and a marked branch hands its thread a conclusion it wrote itself.

## Why

- A branch got the whole parent conversation and no word on what it was for. Asked about one passage, it would answer and then go on to "these five tasks are still open", which belong to the parent.
- Bring back asked a hidden throwaway copy of the branch for a summary and dumped it into the parent's composer. Slow, and odd to send as your own words.
- The agents had the Burrow tools but no picture of the structure they work in, so they only looked at branches when told to.
- Branches must stay cheap: the parent hears about the ones the user picked, nothing else.

## 1. The scope rule

Every branch is told what it is (`burrowd::scope`):

- **Passage branch**: a side branch opened on the quoted passage; stay on it and the user's question; the rest of the conversation is background, its open tasks belong to the thread above; the user may ask for a conclusion that goes back up.
- **Checkpoint branch**: one of possibly several branches from this point, each following one direction; follow the user's question, don't work through the rest of the list above unless asked.
- Continued-on sessions (handover) and roots get no rule.

Where it goes: a `<burrow>` note at the head of the branch's first message, on every agent; clients fold it like the parent's note (§4). Agreed first was the system prompt (Claude Code `--append-system-prompt`, Codex `developerInstructions`) so the rule holds every turn, but that changes the start of what the model is sent: a new branch would lose its parent's prompt cache and read the whole parent again uncached on its first turn, against "branches stay cheap". So only new branches get the rule, and only in their first message. If long branches drift back to the parent's list, the next step is a per-turn hidden reminder after the history (Claude Code's `UserPromptSubmit` hook), which keeps the cache.

## 2. Marking

- The button in a branch's header that was "Bring back" is **Mark for parent**, a toggle (`Thread::marked`, stored). While on, the thread right above it (never further up) hears about it with each message the user sends there. Unmarked branches are silent; the parent can still find them with `burrow_tree`.
- Marking a branch that has no conclusion asks for one (§3), after its running turn if one runs.
- Archiving doesn't unmark: the arrow beside the button offers "Mark and archive".
- A branch the parent's agent may not read (the reading rule, docs/PROFILES.md) can't be marked.
- The parent's composer shows a chip per marked branch: its colour, a bit of its quote, and *conclusion ready*, *writing…*, *continued after its conclusion*, or *conclusion failed* (red, click retries). × unmarks; clicking an outdated chip concludes again.

## 3. Conclusions

- **Conclude** (in the branch's menu, and run by marking) sends a fixed request as a normal, visible turn in the branch (`proto::CONCLUDE_PROMPT`). Its reply is the branch's conclusion (`Thread::conclusion`: the reply's record, its text, when).
- After a conclusion, the branch's composer shows a *Refines the conclusion* chip, on by default: a message sent with it ("shorter", "add X") makes its reply the new conclusion. Turned off (×), the next message is an ordinary turn.
- Any reply can be made the conclusion: "Use as conclusion" in its menu.
- An ordinary turn after the conclusion makes it **outdated** (`Conclusion::stale`). Nothing is rewritten by itself.
- In the branch, the conclusion's reply has a *Conclusion* badge. In the parent, the branch's right-bar card shows the conclusion's first line instead of the latest answer line, and the highlight is drawn as marked (a dashed underline) and concluded.

## 4. What the parent is told

With each message the user sends in a thread with marked branches, a `<burrow>` note goes in front of it:

- A branch's conclusion goes in whole the first time after it is new or changed (`Thread::conclusion_sent` remembers which). After that, one line: marked, conclusion already given above.
- Otherwise one line: still running, being written, failed (read it with `burrow_read_thread`), or continued after its conclusion.
- Each line carries the branch's id, for `burrow_read_conclusion(id)` (only the conclusion) and `burrow_read_thread(id)` (all of it).

Both clients fold the note into a small pill under the message ("2 marked branches"), which opens to show what the agent was told. Other apps (`claude --resume`, the Claude Code app) show it as text.

**Waiting.** While a marked branch's conclusion is still to come (its turn running before an asked conclusion, or the conclusion being written), a message to the parent waits in its queue, labelled *waits for the conclusion of …*, and goes out by itself when the conclusion is in. *Send now* sends it without; ×cancels. A conclusion that fails lets it go out, with the failure in the note.

## 5. The primer

The Burrow MCP server's instructions explain the structure in about ten lines: trees, passage and checkpoint branches, topics, marking and conclusions, and which tool answers what. Every agent with the Burrow tools gets them.

## Gone

Bring back's throwaway summary, its composer text, the "Summarizing…" card, `ClientMsg::BringBack`, `ServerEvent::BringBackReady` and `BringBackChip`.

## Not done

- A conclusion is plain text in the parent's note: no images or attachments.
- The canvas window (docs/CANVAS.md) could show marked and concluded branches; it doesn't yet.
