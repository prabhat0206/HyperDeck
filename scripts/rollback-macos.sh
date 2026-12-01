#!/usr/bin/env bash
set -euo pipefail

APP_BUNDLE="${DESKBOX_APP_BUNDLE:-/Applications/DeskBox.app}"
AGENT_PLIST_NAME="com.prabhat.deskbox.agent.plist"
AGENT_LABEL="com.prabhat.deskbox.agent"
LEGACY_DATA_DIR="$HOME/Library/Application Support/PhoneBox"
LEGACY_PLIST="$HOME/Library/LaunchAgents/net.oxog.phonebox.agent.plist"
DESKBOX_PLIST="$HOME/Library/LaunchAgents/com.prabhat.deskbox.plist"
BACKUP="$LEGACY_DATA_DIR/net.oxog.phonebox.agent.plist.dotnet.bak"
DOTNET_BIN="$LEGACY_DATA_DIR/app/PhoneBoxAgent"
LEGACY_BUNDLE_ID="net.oxog.phonebox.agent"
DESKBOX_BUNDLE_ID="com.prabhat.deskbox"
uid="$(id -u)"

if [ ! -x "$DOTNET_BIN" ]; then
  echo "error: original PhoneBoxAgent not found at $DOTNET_BIN" >&2
  exit 1
fi
if [ ! -f "$BACKUP" ]; then
  echo "error: backup plist not found at $BACKUP" >&2
  exit 1
fi

if [ -x "$APP_BUNDLE/Contents/MacOS/deskbox" ]; then
  "$APP_BUNDLE/Contents/MacOS/deskbox" --unregister-agent "$AGENT_PLIST_NAME" 2>/dev/null || true
fi
launchctl bootout "gui/$uid/$AGENT_LABEL" 2>/dev/null || true
launchctl bootout "gui/$uid/$DESKBOX_BUNDLE_ID" 2>/dev/null || true
launchctl bootout "gui/$uid/$LEGACY_BUNDLE_ID" 2>/dev/null || true
launchctl unload "$DESKBOX_PLIST" 2>/dev/null || true
launchctl unload "$LEGACY_PLIST" 2>/dev/null || true
rm -f "$DESKBOX_PLIST"
rm -rf "$APP_BUNDLE"
pkill -x deskbox 2>/dev/null || true
pkill -x phonebox-agent 2>/dev/null || true
for _ in $(seq 1 20); do
  if ! pgrep -x deskbox >/dev/null 2>&1 && ! pgrep -x phonebox-agent >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

cp "$BACKUP" "$LEGACY_PLIST"
launchctl bootstrap "gui/$uid" "$LEGACY_PLIST" 2>/dev/null || launchctl load "$LEGACY_PLIST"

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
