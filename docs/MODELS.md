# Model lists

The model pickers follow what each agent offers, so a new model (a new Opus,
a new GPT Astra) shows up once the agent's CLI knows it, without a Burrow
release.

| Agent | How Burrow learns its models | When |
|---|---|---|
| Claude Code | `initialize` control request of `claude -p` stream-json (no prompt sent): `models`, aliases resolved (`opus` → `claude-opus-5-6`), efforts per model, the default | daemon start, then every 6 h |
| Codex | `model/list` of `codex app-server` (hidden models left out) | daemon start, then every 6 h |
| Copilot, Antigravity | the `model` option in the `configOptions` a session opens with (or the older `models.availableModels`) | each session that opens |
| OpenCode | its own probe and sessions (unchanged, see the OpenCode adapter) | as before |

Code: `burrow-adapter/src/models.rs` (probes and parsers),
`AgentEvent::ModelsListed` (ACP adapters), `Daemon::set_listed_models` /
`spawn_model_probes` (burrowd `core.rs`). Only `burrowd serve` probes
(`DaemonConfig::probe_models`), so tests never start the real CLIs.

The daemon keeps the lists in `<data dir>/agent-models.json`, so a restart
shows the last ones at once, and sends them as `ServerEvent::AgentModels`
(and in the Snapshot's `agent_models`). An empty answer keeps the last list.

Clients: `view::claude_families`, `view::agent_models` and
`view::model_groups` (desktop) and `claudeFamilies`, `agentModelList` and
`modelGroups` (web) use an agent's listed models when there are any, else
the hardcoded lists (`view::MODELS`, `COPILOT_MODELS`, ...), which are only a
fallback for a first start or an agent that hasn't answered. Claude Code's
names ("Opus 5.6") give the family rows; the family's alias is its name in
lower case, as Claude Code's are.

Live check of the probes: `cargo test -p burrow-adapter live_probes -- --ignored`.
