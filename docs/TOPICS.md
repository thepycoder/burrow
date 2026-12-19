# Topics: what comes next

Topics, the overview, filing and statuses (SPEC §6.5b) are steps 1 to 3 of four. Each step can be used without the next. No new dependencies are expected.

Try a checkout beside the installed Burrow with `scripts/playtest.sh`.

## What agents may read

Replaced by profiles (docs/PROFILES.md): the split is by the session's own profile, not the agent that ran it. Below is how it read before.

Copilot and Codex sessions are work. **Claude and Antigravity never get their titles or contents from Burrow.** The other direction is allowed. This covers Burrow's own features only: an agent with a shell can still open the session files on disk.

## Step 4: the assistant

- One chat box on the overview, for all topics: create, rename, merge and split topics, move sessions, answer "what's the status?".
- Changes happen at once, with Undo. It can't archive, or send messages into sessions.
- Claude by default, under the reading rule above. An agent the user picks in Settings sees everything, Claude included; the setting says so.
- A status written by Copilot or Codex (`TopicStatus::by`) is as much off limits to Claude and Antigravity as their sessions are.
