#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_BUNDLE="${HYPERDECK_APP_BUNDLE:-/Applications/HyperDeck.app}"
AGENT_PLIST_NAME="com.prabhat.hyperdeck.agent.plist"
AGENT_LABEL="com.prabhat.hyperdeck.agent"
BUNDLE_ID="com.prabhat.hyperdeck"

LEGACY_DESKBOX_BUNDLE="/Applications/DeskBox.app"
LEGACY_DESKBOX_AGENT_PLIST="com.prabhat.deskbox.agent.plist"
LEGACY_DESKBOX_AGENT_LABEL="com.prabhat.deskbox.agent"
LEGACY_DESKBOX_BUNDLE_ID="com.prabhat.deskbox"
OLD_DESKBOX_DATA_APP_DIR="$HOME/Library/Application Support/DeskBox/app"
OLD_DESKBOX_USER_PLIST="$HOME/Library/LaunchAgents/com.prabhat.deskbox.plist"

OLD_DATA_APP_DIR="$HOME/Library/Application Support/HyperDeck/app"
OLD_USER_PLIST="$HOME/Library/LaunchAgents/com.prabhat.hyperdeck.plist"
LEGACY_DATA_DIR="$HOME/Library/Application Support/PhoneBox"
LEGACY_PLIST="$HOME/Library/LaunchAgents/net.oxog.phonebox.agent.plist"
LEGACY_BACKUP="$LEGACY_DATA_DIR/net.oxog.phonebox.agent.plist.dotnet.bak"
LEGACY_BUNDLE_ID="net.oxog.phonebox.agent"

BIN_SRC="${HYPERDECK_BIN:-$ROOT/target/release/hyperdeck}"
if [ ! -x "$BIN_SRC" ] && [ -x "$ROOT/hyperdeck" ]; then
  BIN_SRC="$ROOT/hyperdeck"
fi
MRA_STAGE_DIR="${HYPERDECK_MRA_DIR:-$ROOT/target/mediaremote}"
ICON_PNG_SRC="$ROOT/crates/hyperdeck-server/assets/hyperdeck-icon.png"
if [ ! -f "$ICON_PNG_SRC" ] && [ -f "$ROOT/hyperdeck-icon.png" ]; then
  ICON_PNG_SRC="$ROOT/hyperdeck-icon.png"
fi
ICO_SRC="$ROOT/crates/hyperdeck-server/assets/hyperdeck.ico"
BIN_DST="$APP_BUNDLE/Contents/MacOS/hyperdeck"
SIGN_ID="${HYPERDECK_CODESIGN_ID:-${DESKBOX_CODESIGN_ID:-${PHONEBOX_CODESIGN_ID:-}}}"
LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"

if [ "${1:-}" != "--prebuilt" ]; then
  echo "==> Building release binary"
  cargo build --manifest-path "$ROOT/Cargo.toml" --release
  echo "==> Building Settings window"
  cargo build --manifest-path "$ROOT/apps/hyperdeck-desktop/Cargo.toml" --release
  echo "==> Building MediaRemoteAdapter framework"
  bash "$ROOT/scripts/build-mediaremote-adapter.sh" "$MRA_STAGE_DIR"
elif [ ! -d "$MRA_STAGE_DIR/MediaRemoteAdapter.framework" ]; then
  if [ -d "$ROOT/mediaremote/MediaRemoteAdapter.framework" ]; then
    MRA_STAGE_DIR="$ROOT/mediaremote"
  elif [ -x "$ROOT/scripts/build-mediaremote-adapter.sh" ]; then
    echo "==> Building MediaRemoteAdapter framework"
    bash "$ROOT/scripts/build-mediaremote-adapter.sh" "$MRA_STAGE_DIR"
  fi
fi

if [ ! -x "$BIN_SRC" ]; then
  echo "error: release binary missing at $BIN_SRC" >&2
  exit 1
fi
if [ ! -d "$MRA_STAGE_DIR/MediaRemoteAdapter.framework" ] || [ ! -f "$MRA_STAGE_DIR/mediaremote-adapter.pl" ]; then
  echo "error: MediaRemoteAdapter assets missing at $MRA_STAGE_DIR" >&2
  exit 1
fi

VERSION="$(python3 - "$ROOT/Cargo.toml" <<'PY'
import pathlib, re, sys
text = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.M)
print(m.group(1) if m else "1.0.0")
PY
)"

echo "==> Stopping existing agent (keeping .NET PhoneBoxAgent intact for rollback)"
uid="$(id -u)"
if [ -x "$BIN_DST" ]; then
  "$BIN_DST" --unregister-agent "$AGENT_PLIST_NAME" 2>/dev/null || true
fi
if [ -x "$LEGACY_DESKBOX_BUNDLE/Contents/MacOS/deskbox" ]; then
  "$LEGACY_DESKBOX_BUNDLE/Contents/MacOS/deskbox" --unregister-agent "$LEGACY_DESKBOX_AGENT_PLIST" 2>/dev/null || true
fi
launchctl bootout "gui/$uid/$AGENT_LABEL" 2>/dev/null || true
launchctl bootout "gui/$uid/$BUNDLE_ID" 2>/dev/null || true
launchctl bootout "gui/$uid/$LEGACY_DESKBOX_AGENT_LABEL" 2>/dev/null || true
launchctl bootout "gui/$uid/$LEGACY_DESKBOX_BUNDLE_ID" 2>/dev/null || true
launchctl bootout "gui/$uid/$LEGACY_BUNDLE_ID" 2>/dev/null || true
launchctl unload "$OLD_USER_PLIST" 2>/dev/null || true
launchctl unload "$OLD_DESKBOX_USER_PLIST" 2>/dev/null || true
launchctl unload "$LEGACY_PLIST" 2>/dev/null || true
rm -f "$OLD_USER_PLIST" "$OLD_DESKBOX_USER_PLIST"
rm -rf "$OLD_DATA_APP_DIR/HyperDeck.app" "$OLD_DATA_APP_DIR/hyperdeck"
rm -rf "$OLD_DESKBOX_DATA_APP_DIR/DeskBox.app" "$OLD_DESKBOX_DATA_APP_DIR/deskbox"
rm -rf "$LEGACY_DESKBOX_BUNDLE"
pkill -x PhoneBoxAgent 2>/dev/null || true
pkill -x phonebox-agent 2>/dev/null || true
pkill -x deskbox 2>/dev/null || true
pkill -x hyperdeck 2>/dev/null || true
for _ in $(seq 1 20); do
  if ! pgrep -x PhoneBoxAgent >/dev/null 2>&1 && ! pgrep -x phonebox-agent >/dev/null 2>&1 && ! pgrep -x deskbox >/dev/null 2>&1 && ! pgrep -x hyperdeck >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

if [ -f "$LEGACY_PLIST" ]; then
  if [ ! -f "$LEGACY_BACKUP" ]; then
    echo "==> Backing up legacy LaunchAgent plist to $LEGACY_BACKUP"
    mkdir -p "$LEGACY_DATA_DIR"
    cp "$LEGACY_PLIST" "$LEGACY_BACKUP"
  fi
  rm -f "$LEGACY_PLIST"
fi

echo "==> Packaging HyperDeck.app bundle in $APP_BUNDLE"
if [ -z "$SIGN_ID" ]; then
  SIGN_ID="$(security find-identity -v -p codesigning | awk '/"HyperDeck Code Signing"/ {print $2; exit}')"
fi
if [ -z "$SIGN_ID" ]; then
  SIGN_ID="$(security find-identity -p codesigning | awk '/"HyperDeck Code Signing"/ {print $2; exit}')"
fi
if [ -z "$SIGN_ID" ] || [ "$SIGN_ID" = "-" ] || ! security find-identity -p codesigning | grep -q "$SIGN_ID"; then
  SIGN_ID="-"
fi
STAGE_PARENT="$(dirname "$APP_BUNDLE")"
mkdir -p "$STAGE_PARENT"
STAGE_DIR="$(mktemp -d "$STAGE_PARENT/.HyperDeck.stage.XXXXXX")"
PKG_ARGS=()
[ -f "$ICON_PNG_SRC" ] && PKG_ARGS=(--icon "$ICON_PNG_SRC")
# Native Settings window (apps/hyperdeck-desktop); without it Settings opens in the browser.
SETTINGS_BIN_SRC="${HYPERDECK_SETTINGS_BIN:-$ROOT/apps/hyperdeck-desktop/target/release/hyperdeck-settings}"
[ -x "$SETTINGS_BIN_SRC" ] && PKG_ARGS+=(--settings-bin "$SETTINGS_BIN_SRC")
bash "$ROOT/scripts/package-macos.sh" \
  --bin "$BIN_SRC" \
  --mediaremote "$MRA_STAGE_DIR" \
  ${PKG_ARGS[@]+"${PKG_ARGS[@]}"} \
  --version "$VERSION" \
  --out "$STAGE_DIR" \
  --sign "$SIGN_ID"

rm -rf "$APP_BUNDLE"
mv "$STAGE_DIR/HyperDeck.app" "$APP_BUNDLE"
rmdir "$STAGE_DIR" 2>/dev/null || true

if [ -x "$LSREGISTER" ]; then
  "$LSREGISTER" -f "$APP_BUNDLE" >/dev/null 2>&1 || true
fi

echo "==> Registering HyperDeck background agent via SMAppService"
"$BIN_DST" --register-agent "$AGENT_PLIST_NAME"

for _ in $(seq 1 30); do
  if curl -fsS http://127.0.0.1:8765/api/info >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

echo "==> Cutover complete:"
codesign -dvvv "$APP_BUNDLE" 2>&1 | grep -E "Executable|Identifier|Authority|TeamIdentifier"
pgrep -fl hyperdeck
curl -fsS http://127.0.0.1:8765/api/info
echo ""
