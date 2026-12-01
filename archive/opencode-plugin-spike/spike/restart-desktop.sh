#!/bin/bash
# Restarts the desktop app (and its background server, so the plugin bundle is re-read).
cd /home/claude/spike
pkill -f "remote-debugging-port=9333"; pkill -f xvfb-run; pkill -f "opencode-cli serve --service"; sleep 3
. ./env.sh; export MOCK_API_KEY=x
nohup xvfb-run -a -s "-screen 0 1600x1000x24" /home/claude/spike/desktop/opt/OpenCode/ai.opencode --no-sandbox --remote-debugging-port=9333 > desktop.log 2>&1 &
for i in $(seq 1 30); do grep -q "DevTools listening" desktop.log && break; sleep 1; done
sleep 8
