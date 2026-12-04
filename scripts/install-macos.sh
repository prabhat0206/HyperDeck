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
STAGE_PARENT="$(dirname "$APP_BUNDLE")"
mkdir -p "$STAGE_PARENT"
STAGE_BUNDLE="$STAGE_PARENT/.HyperDeck.app.tmp"
rm -rf "$STAGE_BUNDLE"
mkdir -p \
  "$STAGE_BUNDLE/Contents/MacOS" \
  "$STAGE_BUNDLE/Contents/Resources" \
  "$STAGE_BUNDLE/Contents/Frameworks" \
  "$STAGE_BUNDLE/Contents/Library/LaunchAgents"
install -m 755 "$BIN_SRC" "$STAGE_BUNDLE/Contents/MacOS/hyperdeck"
cp -a "$MRA_STAGE_DIR/MediaRemoteAdapter.framework" "$STAGE_BUNDLE/Contents/Frameworks/MediaRemoteAdapter.framework"
install -m 755 "$MRA_STAGE_DIR/mediaremote-adapter.pl" "$STAGE_BUNDLE/Contents/Resources/mediaremote-adapter.pl"

if command -v iconutil >/dev/null 2>&1 && command -v sips >/dev/null 2>&1; then
  ICONSET_TMP="$(mktemp -d "${TMPDIR:-/tmp}/hyperdeck-iconset.XXXXXX")"
  ICON_PNG="$ICONSET_TMP/base.png"
  ICONSET_DIR="$ICONSET_TMP/HyperDeck.iconset"
  mkdir -p "$ICONSET_DIR"
  HAVE_ICON_PNG=0
  if [ -f "$ICON_PNG_SRC" ]; then
    cp "$ICON_PNG_SRC" "$ICON_PNG"
    HAVE_ICON_PNG=1
  elif [ -f "$ICO_SRC" ] && python3 - "$ICO_SRC" "$ICON_PNG" <<'PY'
import pathlib, struct, sys
ico = pathlib.Path(sys.argv[1]).read_bytes()
if len(ico) < 6 or ico[2] != 1 or ico[3] != 0:
    sys.exit(1)
count = ico[4] | (ico[5] << 8)
best, best_w = None, 0
for i in range(count):
    off = 6 + i * 16
    if off + 16 > len(ico):
        break
    size, data_off = struct.unpack_from("<II", ico, off + 8)
    if size >= 24 and data_off + size <= len(ico) and ico[data_off:data_off + 2] == b"\x89P":
        w = struct.unpack_from(">I", ico, data_off + 16)[0]
        if w > best_w:
            best_w = w
            best = ico[data_off:data_off + size]
if not best:
    sys.exit(1)
pathlib.Path(sys.argv[2]).write_bytes(best)
PY
  then
    HAVE_ICON_PNG=1
  fi
  if [ "$HAVE_ICON_PNG" -eq 1 ]; then
    for spec in "icon_16x16.png:16" "icon_16x16@2x.png:32" "icon_32x32.png:32" "icon_32x32@2x.png:64" "icon_128x128.png:128" "icon_128x128@2x.png:256" "icon_256x256.png:256" "icon_256x256@2x.png:512" "icon_512x512.png:512" "icon_512x512@2x.png:1024"; do
      name="${spec%%:*}"
      px="${spec##*:}"
      sips -z "$px" "$px" "$ICON_PNG" --out "$ICONSET_DIR/$name" >/dev/null 2>&1 || true
    done
    iconutil -c icns "$ICONSET_DIR" -o "$STAGE_BUNDLE/Contents/Resources/HyperDeck.icns" 2>/dev/null || true
  fi
  rm -rf "$ICONSET_TMP"
fi

python3 - "$STAGE_BUNDLE/Contents/Info.plist" "$STAGE_BUNDLE/Contents/Library/LaunchAgents/$AGENT_PLIST_NAME" "$BUNDLE_ID" "$AGENT_LABEL" "$VERSION" <<'PY'
import pathlib, plistlib, sys

info_path = pathlib.Path(sys.argv[1])
agent_plist_path = pathlib.Path(sys.argv[2])
bundle_id = sys.argv[3]
agent_label = sys.argv[4]
version = sys.argv[5]

info = {
    "CFBundleDevelopmentRegion": "en",
    "CFBundleExecutable": "hyperdeck",
    "CFBundleIdentifier": bundle_id,
    "CFBundleName": "HyperDeck",
    "CFBundleDisplayName": "HyperDeck",
    "CFBundleIconFile": "HyperDeck",
    "CFBundleInfoDictionaryVersion": "6.0",
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": version,
    "CFBundleVersion": version,
    "LSUIElement": True,
    "LSMinimumSystemVersion": "13.0",
    "NSHighResolutionCapable": True,
}
with info_path.open("wb") as f:
    plistlib.dump(info, f, sort_keys=False)

agent = {
    "Label": agent_label,
    "BundleProgram": "Contents/MacOS/hyperdeck",
    "RunAtLoad": True,
    "KeepAlive": {"SuccessfulExit": False},
    "ProcessType": "Interactive",
    "EnvironmentVariables": {
        "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    },
}
with agent_plist_path.open("wb") as f:
    plistlib.dump(agent, f, sort_keys=False)
PY

if [ -z "$SIGN_ID" ]; then
  SIGN_ID="$(security find-identity -v -p codesigning | awk '/"HyperDeck Code Signing"/ {print $2; exit}')"
fi
if [ -z "$SIGN_ID" ]; then
  SIGN_ID="$(security find-identity -p codesigning | awk '/"HyperDeck Code Signing"/ {print $2; exit}')"
fi
if [ -n "$SIGN_ID" ] && [ "$SIGN_ID" != "-" ] && security find-identity -p codesigning | grep -q "$SIGN_ID"; then
  codesign --force --deep --sign "$SIGN_ID" "$STAGE_BUNDLE"
else
  codesign --force --deep --sign - "$STAGE_BUNDLE"
fi

rm -rf "$APP_BUNDLE"
mv "$STAGE_BUNDLE" "$APP_BUNDLE"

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
