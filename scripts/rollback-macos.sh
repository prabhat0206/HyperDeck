#!/usr/bin/env bash
set -euo pipefail

DATA_DIR="$HOME/Library/Application Support/PhoneBox"
PLIST="$HOME/Library/LaunchAgents/net.oxog.phonebox.agent.plist"
BACKUP="$DATA_DIR/net.oxog.phonebox.agent.plist.dotnet.bak"
DOTNET_BIN="$DATA_DIR/app/PhoneBoxAgent"
BUNDLE_ID="net.oxog.phonebox.agent"
uid="$(id -u)"

if [ ! -x "$DOTNET_BIN" ]; then
  echo "error: original PhoneBoxAgent not found at $DOTNET_BIN" >&2
  exit 1
fi
if [ ! -f "$BACKUP" ]; then
  echo "error: backup plist not found at $BACKUP" >&2
  exit 1
fi

launchctl bootout "gui/$uid/$BUNDLE_ID" 2>/dev/null || true
launchctl unload "$PLIST" 2>/dev/null || true
pkill -x phonebox-agent 2>/dev/null || true
for _ in $(seq 1 20); do
  pgrep -x phonebox-agent >/dev/null 2>&1 || break
  sleep 0.25
done

cp "$BACKUP" "$PLIST"
launchctl bootstrap "gui/$uid" "$PLIST" 2>/dev/null || launchctl load "$PLIST"

for _ in $(seq 1 30); do
  if curl -fsS http://127.0.0.1:8765/api/info >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

echo "==> Rolled back to .NET PhoneBoxAgent:"
pgrep -fl PhoneBoxAgent
curl -fsS http://127.0.0.1:8765/api/info
echo ""
