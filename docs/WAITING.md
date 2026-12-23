# Waiting on you

Agents end almost every reply with a next step, so every thread looks
unfinished. This finds the ones that really still need the user, so a
question asked doesn't get lost.

## What is judged

- After a turn ends and the thread has been still for a minute
  (`waiting::SETTLE_MS`), an agent's small model (the thread's own, or one
  cleared for work: `gist::writers`) reads **only what the user asked** (the
  first two and latest six messages) and **the agent's last reply**: no
  thinking, no tools.
- It answers `DONE` or `WAITING: <what for>`. Done includes "restart it to
  try" and offers of more that weren't asked for. Waiting: open questions
  (a grilling), a stop part way, real work left to the user.
- Threads of the last 14 days, not archived. Unchanged text isn't asked again
  (digest).
- A thread asking for a permission or an answer right now is listed without a
  judgment, and can't be waved off.

## The overview

**WAITING ON YOU** sits between the hot topics (and loose sessions) and
EARLIER: each thread with what it waits for, where it sits, and its age. A
press opens it. **Done** takes it off (`ClientMsg::DismissWaiting`), until
the thread goes on. Sending a message clears it too, until it is judged again
after the turn. Hidden while searching.

## Training data

`thread_waiting` in burrow.db keeps one row per verdict, never deleted:
the exact `input` judged, the model's verdict and reason, which backend, when,
and `dismissed_at` when the user overruled it. Rows with `waits = 1` and
`dismissed_at` set are false positives. Threads the user answered after a
`waits = 1` verdict are likely true positives. There is no way yet to flag a
missed one (a false negative).

    sqlite3 ~/.local/share/burrow/burrow.db \
      "SELECT waits, dismissed_at IS NOT NULL, reason, input FROM thread_waiting"
