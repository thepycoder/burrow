# Burrow to-do

- [ ] **New thread from the sidebar:** a "+" on each project row in the left bar starts a new session in that project's folder (skipping the folder picker).
- [ ] **Default model settings with versions and effort:** Settings › "Model for new sessions" should offer the exact versions (Opus 5.5, Fable 5.2, …) and the effort levels, like the composer's picker. `default_model` and `default_effort` already exist as settings; only the Settings page still shows the old Default/Opus/Sonnet/Haiku list.
- [ ] **File upload button in the prompt box:** make attaching obvious inside the text box. A paperclip already sits under the input (desktop only, sends file paths); decide whether it should move into the input row, accept drag-and-drop, and work from the phone (real uploads to the daemon).
- [ ] **Dictation button in the prompt box:** a microphone button that records speech and types the transcript into the composer.
- [ ] **Ultracode toggle in the composer:** an on/off switch like the desktop app's, so the thread's next messages run in Claude Code's ultracode (multi-agent workflow) mode. Find out how the CLI enables it (prompt keyword vs. a flag or setting), then show it as a pill next to the model picker and remember it per thread.
