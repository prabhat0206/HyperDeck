#!/usr/bin/env bash
set -euo pipefail

APP_BUNDLE="${HYPERDECK_APP_BUNDLE:-/Applications/HyperDeck.app}"
AGENT_PLIST_NAME="com.prabhat.hyperdeck.agent.plist"
AGENT_LABEL="com.prabhat.hyperdeck.agent"
LEGACY_DATA_DIR="$HOME/Library/Application Support/PhoneBox"
LEGACY_PLIST="$HOME/Library/LaunchAgents/net.oxog.phonebox.agent.plist"
HYPERDECK_PLIST="$HOME/Library/LaunchAgents/com.prabhat.hyperdeck.plist"
BACKUP="$LEGACY_DATA_DIR/net.oxog.phonebox.agent.plist.dotnet.bak"
DOTNET_BIN="$LEGACY_DATA_DIR/app/PhoneBoxAgent"
LEGACY_BUNDLE_ID="net.oxog.phonebox.agent"
HYPERDECK_BUNDLE_ID="com.prabhat.hyperdeck"
uid="$(id -u)"

if [ ! -x "$DOTNET_BIN" ]; then
  echo "error: original PhoneBoxAgent not found at $DOTNET_BIN" >&2
  exit 1
fi
if [ ! -f "$BACKUP" ]; then
  echo "error: backup plist not found at $BACKUP" >&2
  exit 1
fi

if [ -x "$APP_BUNDLE/Contents/MacOS/hyperdeck" ]; then
  "$APP_BUNDLE/Contents/MacOS/hyperdeck" --unregister-agent "$AGENT_PLIST_NAME" 2>/dev/null || true
fi
launchctl bootout "gui/$uid/$AGENT_LABEL" 2>/dev/null || true
launchctl bootout "gui/$uid/$HYPERDECK_BUNDLE_ID" 2>/dev/null || true
launchctl bootout "gui/$uid/com.prabhat.deskbox.agent" 2>/dev/null || true
launchctl bootout "gui/$uid/com.prabhat.deskbox" 2>/dev/null || true
launchctl bootout "gui/$uid/$LEGACY_BUNDLE_ID" 2>/dev/null || true
launchctl unload "$HYPERDECK_PLIST" 2>/dev/null || true
launchctl unload "$LEGACY_PLIST" 2>/dev/null || true
rm -f "$HYPERDECK_PLIST"
rm -rf "$APP_BUNDLE"
pkill -x hyperdeck 2>/dev/null || true
pkill -x deskbox 2>/dev/null || true
pkill -x phonebox-agent 2>/dev/null || true
for _ in $(seq 1 20); do
  if ! pgrep -x hyperdeck >/dev/null 2>&1 && ! pgrep -x deskbox >/dev/null 2>&1 && ! pgrep -x phonebox-agent >/dev/null 2>&1; then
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
