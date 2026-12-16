# Topics: what comes next

Topics and the overview (SPEC §6.5b) are step 1 of four. Each step can be used without the next. No new dependencies are expected.

Try a checkout beside the installed Burrow with `scripts/playtest.sh`.

## What agents may read

Copilot and Codex sessions are work. **Claude and Antigravity never get their titles or contents from Burrow.** The other direction is allowed. This covers Burrow's own features only: an agent with a shell can still open the session files on disk.

## Step 2: filing

- A new session is filed by its own agent's small model, as titles are (`AgentAdapter::title`), into an existing topic.
- A new topic is made only when at least two loose sessions belong together.
- A tree with `topic_set` is never moved.
- Claude and Antigravity aren't told of topics that hold only Copilot and Codex sessions.
- First run: sessions started in Burrow in the last 30 days.

## Step 3: status

- Each topic gets at most four short lines: done today, where it stands, ongoing, next. Each links to the session it came from.
- The agent used most in the topic writes it. If that is Claude or Antigravity, work sessions are left out, and the status says how many.
- Written only while the overview is open, and only for topics that changed. The last version shows at once, with its age.
- The strip at the top of the page is put together from the topics' own lines, without a model, so no agent reads across all topics.

## Step 4: the assistant

- One chat box on the overview, for all topics: create, rename, merge and split topics, move sessions, answer "what's the status?".
- Changes happen at once, with Undo. It can't archive, or send messages into sessions.
- Claude by default, under the reading rule above. An agent the user picks in Settings sees everything, Claude included; the setting says so.
