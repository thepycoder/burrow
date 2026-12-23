# Profiles: work and hobby

Status: built (2026-12-19), all four steps. Each is usable without the next.

## Why

The user works with Codex and Copilot, which their employer allows to see work data. They also use every agent (Claude, Antigravity, OpenCode, Codex, Copilot) for hobby projects. **Burrow must never hand the contents of a work session to an agent that isn't allowed to see work data.** That is the one barrier this design is for.

What is *not* the goal:

- Splitting the agents' own history. `~/.codex`, `~/.copilot` and the others stay one shared store; the native Codex, ChatGPT and Copilot apps keep showing every session, work and hobby. No second logins, no second `CODEX_HOME`.
- A hard wall. An agent with a shell can still read the session files on disk (as today, docs/TOPICS.md).
- Following work content that a work-cleared agent copied into a hobby session. A hobby Codex session can read a work session; if it pastes work code into its reply and Claude later reads that hobby session, that passes through. Judged too unlikely to guard against for now.

## The rule

Every session has a **profile**: `work` or `hobby`. Every agent is either **cleared for work** or not.

| Reading agent | Work sessions | Hobby sessions |
|---|---|---|
| Cleared (Codex, Copilot), in any session | yes | yes |
| Not cleared (Claude, Antigravity, OpenCode) | never | yes, whichever agent ran them |

What a session may read depends on **the agent that reads**, not on the session it runs in. A hobby session on Codex sees work sessions; a hobby session on Codex is visible to Claude.

This replaces today's rule, which looks at the agent that *ran* the session (`backends::is_work(other.backend)`): a hobby session on Codex is currently hidden from Claude, and a Claude session is shown to every work agent. In code: `may_read(reader_backend, other_backend)` becomes `may_read(reader_backend, other_profile)` = `cleared(reader) || other_profile == hobby`. It must stay one function that every reader goes through (`mcp.rs`, `filing.rs`, `status.rs`, and the new tools below), with one test that runs every MCP tool from a Claude session and checks that no work id, title or text comes back.

## Off unless asked for

Profiles are for people who keep work apart; nobody else should see them. **Without a `[work]` section in `config.toml` Burrow behaves exactly as before**: one window shows every session, and a session's profile follows its agent (Codex and Copilot sessions are work, the rest hobby), which is the old rule.

```toml
# config.toml
[work]
agents = ["codex", "copilot"]   # optional: the agents cleared for work (default these two)
```

With the section, the window decides: everything started in a work window is work, everything started elsewhere hobby, whatever the agent. OpenCode stays uncleared even when it runs an OpenAI model.

A session's profile is set when it starts, and either window moves it to the other side (changed 2026-12-23, after the migration put every Codex and Copilot session on the work side, hobby projects too, and left work done on Claude in hobby):

- **Move to work** (hobby window) or **Move to hobby** (work window) in a session's menu, desktop and phone, moves its whole tree. It leaves its topic, which is of the other side, and is filed again on the new side.
- The same in a topic's menu (desktop) moves the topic with all its sessions; a topic of the same name on the other side takes them instead.
- Any agent's session may move to work. A work session that ran on an agent not cleared for work (Claude, say) keeps running there, as that agent wrote it; it is filed by a cleared agent, and other uncleared agents can't read it. New sessions in a work window still start only on cleared agents.
- `ClientMsg::SetWork` / `SetTopicWork`; the window the session left drops it at once (`ThreadsRemoved`). Both need profiles on (`features::PROFILES`).

No badges and no picker.

## Step 1: profile on sessions and topics

- `thread.profile` (`work` | `hobby`; branches and hand-overs inherit their parent's) and `topic.profile`. Store migration: a `profile` column defaulting to `hobby`, then `work` for threads whose backend is Copilot or Codex and for topics named by them or holding only their sessions. So existing sessions are split as before.
- Sessions Burrow finds on disk (the background scan, `Import`) are `work` when a cleared agent ran them, `hobby` otherwise.
- A work session only runs on a cleared agent: with profiles on, a work window offers only those, and the daemon refuses others for a work session.
- Filing (`filing.rs`): sessions are filed only with sessions and topics of their own profile. Work sessions are filed by a cleared agent's small model; hobby by any. Topic briefs (`status.rs`) likewise.
- MCP (`mcp.rs`): the four tools filter with the new rule. Lists default to the calling session's own profile, for relevance; a cleared reader may pass `profile: "work" | "hobby" | "all"`.

## Step 2: windows

With profiles on, a window belongs to one profile, chosen when it opens; everything started in it gets that profile. Both run at once against the one daemon.

- Desktop: `burrow` opens Hobby (as now), `burrow --work` opens Work (`burrow-ui --profile work`). The tray menu offers the work window too.
- Web / phone: `/?profile=work`, sent on the connection. Two home-screen icons are possible from two start URLs.
- A window lists only its own profile: left bar, overview, topics, search, Recent, Pinned, the import list. A work window's agent picker offers only cleared agents.
- Look: Hobby stays exactly as it is. Work gets dark blue sidebars and header (`Theme::app`) instead of the dark grey, a light blue tint in the light theme, and the title "Burrow · Work". That is the only visible difference.
- `scripts/install-desktop.sh` installs a second launcher, "Burrow Work" (`burrow-work.desktop`), when config.toml has `[work]`. A work window has its own app id (`burrow-work`), so the task bar keeps it apart from the hobby window.

## Step 3: search and read across sessions (MCP)

Within what the rule allows, defaulting to the caller's profile:

- `burrow_search(query, agent?, since?, topic?, profile?)`: titles, first prompts and answers across sessions; full text later through an SQLite FTS5 index filled by the existing scan, with the profile filter inside the query.
- `burrow_sessions(agent?, folder?, since?, state?, profile?)`: recent sessions across topics ("what did Codex do in this repo this week").
- `burrow_read_thread(id, from?, turns?, tools?)`: pages from the start or the end, tool output optional, so long threads fit.
- `burrowd mcp --profile hobby|work --agent <backend>` without a thread, for agents started in a terminal.

## Step 4: continue on another agent

When an agent is out of credits, carry the session on with another.

- A checkpoint branch after the latest reply that runs on a different agent: same folder, topic and profile, shown in the tree with its agent's badge. This breaks the rule that a branch runs on its parent's agent (`core.rs`, `backend: parent.backend.clone()`).
- No native fork: a new session whose first message Burrow writes (`handover.rs`): where it ran, the Burrow thread id for `burrow_read_thread`, and the conversation so far inline, earlier switches included. Up to 120k characters (about 30k tokens) it is all of it with tool calls; longer, without tool calls, then only its end.
- Switching is done from the composer, at any turn: the agent pill shows on every thread that has a session and isn't running (desktop and phone). Picking another agent there sends the next message as `ContinueOn` with what was typed; the new thread opens in the old one's place. The pill offers only the agents the session's profile allows (`features::cleared`), so a work session never moves to Claude. The new agent starts on its default model (the model pill hides until then). Not done yet: offering it on a turn that failed on a used-up quota.
- The branch's anchor is a checkpoint with `handover` set. Its transcript, as clients and `open_view` see it (`Daemon::shown_view`), is the parent's shown view up to the reply it continued from, a "Continued on …" notice, then the new session's own messages (turns numbered on), with the first message shown as what the user asked (`proto::strip_handover`). No "Checkpoint branch" pin.
- Branching from a message from before the switch forks the earlier thread that holds it (`Daemon::owner_of`). Editing such a prompt is refused.
- Rewriting one agent's session file into another's format is left out: tool calls differ too much.
