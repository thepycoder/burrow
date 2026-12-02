# Burrow to-do

- [x] **New thread from the sidebar:** a "+" on each project row in the left bar starts a new session in that project's folder (skipping the folder picker).
- [x] **Default model settings with versions and effort:** Settings › "Model for new sessions" should offer the exact versions (Opus 5.5, Fable 5.2, …) and the effort levels, like the composer's picker. `default_model` and `default_effort` already exist as settings; only the Settings page still shows the old Default/Opus/Sonnet/Haiku list.
- [ ] **File upload button in the prompt box:** make attaching obvious inside the text box. A paperclip already sits under the input (desktop only, sends file paths); decide whether it should move into the input row, accept drag-and-drop, and work from the phone (real uploads to the daemon).
  - Done on the desktop: the paperclip sits in the input row, and files can be dropped anywhere over the conversation. The daemon accepts uploads (`ClientMsg::Upload`). Still open: a phone client that uses them.
- [x] **Dictation button in the prompt box:** a microphone button that records speech and types the transcript into the composer.
  - The daemon transcribes through an OpenAI-compatible speech-to-text API (`[dictation]` in config.toml, or `OPENAI_API_KEY` / `MISTRAL_API_KEY`). The desktop records with pw-record/parecord/arecord; the phone records in the page (HTTPS needed) or falls back to the phone's recorder app.
- [x] **Ultracode toggle in the composer:** an on/off switch like the desktop app's, so the thread's next messages run in Claude Code's ultracode (multi-agent workflow) mode. Find out how the CLI enables it (prompt keyword vs. a flag or setting), then show it as a pill next to the model picker and remember it per thread.
  - Claude Code's session-scoped `ultracode` settings key: `--settings {"ultracode":true}` at launch, and `apply_flag_settings` on a running process.
