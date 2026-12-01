#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="$HOME/Library/Application Support/PhoneBox/app"
DATA_DIR="$HOME/Library/Application Support/PhoneBox"
PLIST="$HOME/Library/LaunchAgents/net.oxog.phonebox.agent.plist"
BACKUP="$DATA_DIR/net.oxog.phonebox.agent.plist.dotnet.bak"
BIN_SRC="$ROOT/target/release/phonebox-agent"
BIN_DST="$APP_DIR/phonebox-agent"
SIGN_ID="${PHONEBOX_CODESIGN_ID:-631CDCD483F4AEAF1C650DCE03142D57447BE038}"
BUNDLE_ID="net.oxog.phonebox.agent"

if [ "${1:-}" != "--prebuilt" ]; then
  echo "==> Building release binary"
  cargo build --manifest-path "$ROOT/Cargo.toml" --release
fi

if [ ! -x "$BIN_SRC" ]; then
  echo "error: release binary missing at $BIN_SRC" >&2
  exit 1
fi

echo "==> Stopping existing agent (keeping PhoneBoxAgent intact for rollback)"
uid="$(id -u)"
launchctl bootout "gui/$uid/$BUNDLE_ID" 2>/dev/null || true
launchctl unload "$PLIST" 2>/dev/null || true
pkill -x PhoneBoxAgent 2>/dev/null || true
pkill -x phonebox-agent 2>/dev/null || true
for _ in $(seq 1 20); do
  if ! pgrep -x PhoneBoxAgent >/dev/null 2>&1 && ! pgrep -x phonebox-agent >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

echo "==> Installing Rust binary to $BIN_DST"
mkdir -p "$APP_DIR"
install -m 755 "$BIN_SRC" "$BIN_DST.tmp"
if security find-identity -v -p codesigning | grep -q "$SIGN_ID"; then
  codesign --force --sign "$SIGN_ID" -i "$BUNDLE_ID" "$BIN_DST.tmp"
else
  codesign --force --sign - -i "$BUNDLE_ID" "$BIN_DST.tmp"
fi
mv -f "$BIN_DST.tmp" "$BIN_DST"

if [ -f "$PLIST" ] && [ ! -f "$BACKUP" ]; then
  echo "==> Backing up original .NET LaunchAgent plist to $BACKUP"
  cp "$PLIST" "$BACKUP"
fi

echo "==> Updating $PLIST"
python3 - "$PLIST" "$BACKUP" "$BIN_DST" <<'PY'
import pathlib, plistlib, sys

plist_path = pathlib.Path(sys.argv[1])
backup_path = pathlib.Path(sys.argv[2])
bin_dst = sys.argv[3]

src = backup_path if backup_path.exists() else plist_path
if src.exists():
    with src.open("rb") as f:
        data = plistlib.load(f)
else:
    data = {
        "Label": "net.oxog.phonebox.agent",
        "RunAtLoad": True,
        "KeepAlive": {"SuccessfulExit": False},
        "EnvironmentVariables": {
            "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        },
    }

data["ProgramArguments"] = [bin_dst]
env = dict(data.get("EnvironmentVariables") or {})
env.pop("DOTNET_gcServer", None)
env.pop("DOTNET_EnableDiagnostics", None)
data["EnvironmentVariables"] = env

plist_path.parent.mkdir(parents=True, exist_ok=True)
with plist_path.open("wb") as f:
    plistlib.dump(data, f, sort_keys=False)
PY

echo "==> Starting LaunchAgent $BUNDLE_ID"
launchctl bootstrap "gui/$uid" "$PLIST" 2>/dev/null || launchctl load "$PLIST"

for _ in $(seq 1 30); do
  if curl -fsS http://127.0.0.1:8765/api/info >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

echo "==> Cutover complete:"
codesign -dvvv "$BIN_DST" 2>&1 | grep -E "Executable|Identifier|Authority|TeamIdentifier"
pgrep -fl phonebox-agent
curl -fsS http://127.0.0.1:8765/api/info
echo ""
