#!/usr/bin/env bash
# HyperDeck one-line installer for macOS (Apple Silicon, macOS 13+).
#
#   curl -fsSL https://raw.githubusercontent.com/prabhat0206/HyperDeck/main/scripts/install.sh | bash
#
# Downloads the release zip from GitHub, checks it against the release's SHA256SUMS.txt, installs
# HyperDeck.app into /Applications, starts the background agent and opens Settings.
#
#   HYPERDECK_VERSION=0.10.5 ... | bash     install a specific release
#   HYPERDECK_CHANNEL=nightly ... | bash    install the latest build from main
#   ... | bash -s -- --uninstall           remove the app (keeps your settings)
set -euo pipefail

REPO="${HYPERDECK_REPO:-prabhat0206/HyperDeck}"
APP="/Applications/HyperDeck.app"
AGENT_PLIST="com.prabhat.hyperdeck.agent.plist"
AGENT_LABEL="com.prabhat.hyperdeck.agent"
PORT=8765

say() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

stop_agent() {
  local uid; uid="$(id -u)"
  if [ -x "$APP/Contents/MacOS/hyperdeck" ]; then
    "$APP/Contents/MacOS/hyperdeck" --unregister-agent "$AGENT_PLIST" >/dev/null 2>&1 || true
  fi
  for label in "$AGENT_LABEL" com.prabhat.hyperdeck com.prabhat.deskbox.agent com.prabhat.deskbox; do
    launchctl bootout "gui/$uid/$label" >/dev/null 2>&1 || true
  done
  pkill -f "$APP/Contents/MacOS/hyperdeck" >/dev/null 2>&1 || true
  sleep 1
}

if [ "${1:-}" = "--uninstall" ]; then
  say "Stopping HyperDeck"
  stop_agent
  rm -rf "$APP"
  say "HyperDeck removed. Settings remain in ~/Library/Application Support/HyperDeck (delete it to reset)."
  exit 0
fi

[ "$(uname -s)" = "Darwin" ] || die "HyperDeck's computer app runs on macOS."
[ "$(uname -m)" = "arm64" ] || die "this build needs an Apple Silicon Mac (M1 or newer)."
major="$(sw_vers -productVersion | cut -d. -f1)"
[ "$major" -ge 13 ] || die "HyperDeck needs macOS 13 (Ventura) or newer."

if [ "${HYPERDECK_CHANNEL:-}" = "nightly" ]; then
  TAG="nightly"; VERSION="nightly"
elif [ -n "${HYPERDECK_VERSION:-}" ]; then
  VERSION="${HYPERDECK_VERSION#v}"; TAG="v$VERSION"
else
  TAG="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n1)"
  [ -n "$TAG" ] || die "could not find the latest release of $REPO."
  VERSION="${TAG#v}"
fi

ZIP="HyperDeck-$VERSION-macos-arm64.zip"
BASE="${HYPERDECK_BASE_URL:-https://github.com/$REPO/releases/download/$TAG}"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/hyperdeck-install.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

say "Downloading HyperDeck $VERSION"
curl -fL --progress-bar -o "$TMP/$ZIP" "$BASE/$ZIP"
curl -fsSL -o "$TMP/SHA256SUMS.txt" "$BASE/SHA256SUMS.txt"

say "Verifying checksum"
expected="$(awk -v f="$ZIP" '$2 == f || $2 == "*"f {print $1}' "$TMP/SHA256SUMS.txt")"
[ -n "$expected" ] || die "$ZIP is not listed in SHA256SUMS.txt."
actual="$(shasum -a 256 "$TMP/$ZIP" | awk '{print $1}')"
[ "$expected" = "$actual" ] || die "checksum mismatch for $ZIP (expected $expected, got $actual)."

say "Installing to $APP"
stop_agent
rm -rf "$APP"
ditto -x -k "$TMP/$ZIP" /Applications
[ -x "$APP/Contents/MacOS/hyperdeck" ] || die "the download did not contain HyperDeck.app."
xattr -dr com.apple.quarantine "$APP" 2>/dev/null || true

say "Starting the background agent"
# --setup-agent installs the LaunchAgent for this build (~/Library/LaunchAgents) and waits until it answers.
if "$APP/Contents/MacOS/hyperdeck" --setup-agent; then
  open "http://127.0.0.1:$PORT/"
  say "HyperDeck $VERSION is running. Settings opened in your browser; pair your phone from there."
else
  say "Installed. If HyperDeck does not start, allow it in System Settings > General > Login Items, then open HyperDeck from Applications."
fi
