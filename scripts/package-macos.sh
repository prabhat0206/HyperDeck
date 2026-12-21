#!/usr/bin/env bash
# Build HyperDeck.app from a compiled `hyperdeck` binary and the MediaRemoteAdapter build output.
#
# Used by scripts/install-macos.sh (local installs) and by the release workflow (zip/DMG downloads).
# It only assembles and signs the bundle; it does not install, register or start anything.
#
#   scripts/package-macos.sh --bin target/release/hyperdeck --mediaremote target/mediaremote \
#       --version 0.10.5 --out dist [--icon assets/hyperdeck-icon.png] [--sign "HyperDeck Code Signing"]
#       [--keychain path/to/signing.keychain-db] [--settings-bin path/to/hyperdeck-settings]
#
# --settings-bin bundles the native Settings window (apps/hyperdeck-desktop) as
# Contents/Helpers/HyperDeck Settings.app; without it Settings opens in the browser.
# --sign takes a code-signing identity (name or SHA-1); "-" or no identity means ad-hoc signing.
# No hardened runtime: it is only required for notarization, which these builds do not use.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BUNDLE_ID="com.prabhat.hyperdeck"
AGENT_LABEL="com.prabhat.hyperdeck.agent"
AGENT_PLIST_NAME="com.prabhat.hyperdeck.agent.plist"

BIN=""
MRA_DIR=""
VERSION=""
OUT=""
ICON_PNG="$ROOT/crates/hyperdeck-server/assets/hyperdeck-icon.png"
ICO="$ROOT/crates/hyperdeck-server/assets/hyperdeck.ico"
SIGN_ID="-"
KEYCHAIN=""
SETTINGS_BIN=""
SETTINGS_BUNDLE_ID="com.prabhat.hyperdeck.settings"

usage() { sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
while [ $# -gt 0 ]; do
  case "$1" in
    --bin) BIN="$2"; shift 2 ;;
    --mediaremote) MRA_DIR="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --icon) ICON_PNG="$2"; shift 2 ;;
    --sign) SIGN_ID="${2:--}"; shift 2 ;;
    --keychain) KEYCHAIN="$2"; shift 2 ;;
    --settings-bin) SETTINGS_BIN="$2"; shift 2 ;;
    -h|--help) usage ;;
    *) echo "error: unknown option $1" >&2; usage ;;
  esac
done

[ -x "$BIN" ] || { echo "error: --bin must point to the compiled hyperdeck binary" >&2; exit 1; }
[ -d "$MRA_DIR/MediaRemoteAdapter.framework" ] && [ -f "$MRA_DIR/mediaremote-adapter.pl" ] \
  || { echo "error: --mediaremote must contain MediaRemoteAdapter.framework and mediaremote-adapter.pl" >&2; exit 1; }
[ -n "$VERSION" ] || { echo "error: --version is required" >&2; exit 1; }
[ -n "$OUT" ] || { echo "error: --out is required" >&2; exit 1; }
[ -z "$SETTINGS_BIN" ] || [ -x "$SETTINGS_BIN" ] || { echo "error: --settings-bin must point to the compiled hyperdeck-settings binary" >&2; exit 1; }

mkdir -p "$OUT"
APP="$OUT/HyperDeck.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Frameworks" "$APP/Contents/Library/LaunchAgents"
install -m 755 "$BIN" "$APP/Contents/MacOS/hyperdeck"
cp -a "$MRA_DIR/MediaRemoteAdapter.framework" "$APP/Contents/Frameworks/MediaRemoteAdapter.framework"
install -m 755 "$MRA_DIR/mediaremote-adapter.pl" "$APP/Contents/Resources/mediaremote-adapter.pl"

# App icon: prefer the PNG, else the largest PNG frame inside the .ico.
if command -v iconutil >/dev/null 2>&1 && command -v sips >/dev/null 2>&1; then
  ICONSET_TMP="$(mktemp -d "${TMPDIR:-/tmp}/hyperdeck-iconset.XXXXXX")"
  BASE_PNG="$ICONSET_TMP/base.png"
  ICONSET_DIR="$ICONSET_TMP/HyperDeck.iconset"
  mkdir -p "$ICONSET_DIR"
  HAVE_ICON_PNG=0
  if [ -f "$ICON_PNG" ]; then
    cp "$ICON_PNG" "$BASE_PNG"
    HAVE_ICON_PNG=1
  elif [ -f "$ICO" ] && python3 - "$ICO" "$BASE_PNG" <<'PY'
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
      sips -z "${spec##*:}" "${spec##*:}" "$BASE_PNG" --out "$ICONSET_DIR/${spec%%:*}" >/dev/null 2>&1 || true
    done
    iconutil -c icns "$ICONSET_DIR" -o "$APP/Contents/Resources/HyperDeck.icns" 2>/dev/null || true
  fi
  rm -rf "$ICONSET_TMP"
fi

python3 - "$APP/Contents/Info.plist" "$APP/Contents/Library/LaunchAgents/$AGENT_PLIST_NAME" "$BUNDLE_ID" "$AGENT_LABEL" "$VERSION" <<'PY'
import pathlib, plistlib, sys

info_path, agent_path, bundle_id, agent_label, version = sys.argv[1:6]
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
    "NSMicrophoneUsageDescription": "HyperDeck uses the microphone for voice talk with your AI assistant and for phone dictation.",
    "NSAppleEventsUsageDescription": "HyperDeck controls the Dock and running apps from your phone.",
    "NSBluetoothAlwaysUsageDescription": "HyperDeck uses Bluetooth to discover and control nearby BLE smart lights.",
    "NSAudioCaptureUsageDescription": "HyperDeck captures system audio so your BLE smart lights can react in real time to music playing on this Mac.",
}
with open(info_path, "wb") as f:
    plistlib.dump(info, f, sort_keys=False)

agent = {
    "Label": agent_label,
    "BundleProgram": "Contents/MacOS/hyperdeck",
    "RunAtLoad": True,
    "KeepAlive": {"SuccessfulExit": False},
    "ProcessType": "Interactive",
    "EnvironmentVariables": {
        "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        # Tells the binary it runs as the background agent rather than a Finder/Dock launch.
        "HYPERDECK_LAUNCHD": "1",
    },
}
with open(agent_path, "wb") as f:
    plistlib.dump(agent, f, sort_keys=False)
PY

# Native Settings window helper: a regular app (Dock icon while its window is open) that quits when
# the window closes, while the agent above stays an LSUIElement with only its menu bar icon.
HELPER="$APP/Contents/Helpers/HyperDeck Settings.app"
if [ -n "$SETTINGS_BIN" ]; then
  mkdir -p "$HELPER/Contents/MacOS" "$HELPER/Contents/Resources"
  install -m 755 "$SETTINGS_BIN" "$HELPER/Contents/MacOS/hyperdeck-settings"
  [ -f "$APP/Contents/Resources/HyperDeck.icns" ] && cp "$APP/Contents/Resources/HyperDeck.icns" "$HELPER/Contents/Resources/HyperDeck.icns"
  python3 - "$HELPER/Contents/Info.plist" "$SETTINGS_BUNDLE_ID" "$VERSION" <<'PY'
import plistlib, sys

info_path, bundle_id, version = sys.argv[1:4]
info = {
    "CFBundleDevelopmentRegion": "en",
    "CFBundleExecutable": "hyperdeck-settings",
    "CFBundleIdentifier": bundle_id,
    # Shown in the Dock and the menu bar while the window is open.
    "CFBundleName": "HyperDeck",
    "CFBundleDisplayName": "HyperDeck",
    "CFBundleIconFile": "HyperDeck",
    "CFBundleInfoDictionaryVersion": "6.0",
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": version,
    "CFBundleVersion": version,
    "LSMinimumSystemVersion": "13.0",
    "LSMultipleInstancesProhibited": True,
    "NSHighResolutionCapable": True,
    # The window only talks to the local agent over plain HTTP on 127.0.0.1.
    "NSAppTransportSecurity": {"NSAllowsLocalNetworking": True},
}
with open(info_path, "wb") as f:
    plistlib.dump(info, f, sort_keys=False)
PY
fi

# Sign inside out (nested code first, the bundle last); --deep is deprecated for signing.
sign() {
  local args=(--force --timestamp=none --sign "$SIGN_ID")
  [ -n "$KEYCHAIN" ] && args+=(--keychain "$KEYCHAIN")
  codesign "${args[@]}" "$@"
}
sign "$APP/Contents/Frameworks/MediaRemoteAdapter.framework"
if [ -n "$SETTINGS_BIN" ]; then
  sign -i "$SETTINGS_BUNDLE_ID" "$HELPER/Contents/MacOS/hyperdeck-settings"
  sign "$HELPER"
fi
sign -i "$BUNDLE_ID" "$APP/Contents/MacOS/hyperdeck"
sign "$APP"
codesign --verify --strict --verbose=1 "$APP"
echo "==> Built $APP (version $VERSION, signed with ${SIGN_ID})"
